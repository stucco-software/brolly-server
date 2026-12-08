# The Social Graph, for Tasks: Implementation Plan

<!-- doc-paths: skip -->
<!-- The plan names files it creates (server/tests/social_graph.rs, ADR 0025)
     and a spec in another repository, so not every path it cites resolves
     here until it lands. -->

**Status:** Done, 2026-12-08: 9e2e97b..6447297 and the review commit after it. Landed in plan order: BR1 (9e2e97b, 88cf8f6, a38e023, 6f4bbdf), BR5 (4b5f7d1), BR2 (22f63b8, 2da4608, 1e8e5a5), BR3 (70a3228, 9a452b1, 0164e51, 1fe42ee, 79a45bf), BR4 (41bf747, 1112286), BR6 (1143807), ADR 0025 (6447297). f46c2d4, from stage 4b, gave the `social_graph` harness `member_locks`. Review fixes: Solid sessions on the social surface answer like the pod does (6f4bbdf); the lifecycle holds under late answers, re-sends and races (1e8e5a5); the follow endpoints match what Mastodon apps expect (79a45bf); the final review added a `POST` preflight to the CORS test and a `PATCH` case for the reserved account link. Divergences from the code below: `follows::drop` is `follows::remove`, `outbox::as_activity_pub` is `as_activity_now`, and follow handling lives in `server/src/follow_lifecycle.rs`.

> **For agentic workers:** REQUIRED: Use superpowers:subagent-driven-development (if subagents available) or superpowers:executing-plans to implement this plan. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A member's Solid-OIDC session can follow, unfollow, approve and list people through the Mastodon API and the outbox. Follows go through a real request → accept lifecycle, each recorded with its time in both members' pods. A WebID and its actor name each other.

**Architecture:**

- **BR1, sign-in.** `mastodon_api::authenticated` and `outbox::publish` accept a DPoP-bound Solid token through `pod::subject_for`, for a local, active member only.
- **BR5, then BR2, the follow lifecycle.** Follow state moves to one edge model in `brolly_activitypub::follows`: four roles (follower, following, pending, requested), each with its time and the id of the `Follow` that made it. The outbox and local delivery then run `Follow` → `Accept` / `Reject` / `Undo` over that model.
- **BR3, Mastodon endpoints.** They read the edges.
- **BR4, WebID ↔ actor.** The actor document gains `webid`, and the profile gains `foaf:account`, as reserved, server-derived positions.
- **BR6.** Pins export and CORS with tests.

**Tech Stack:** Rust 2024, axum 0.8, oxigraph 0.5, `brolly_activitypub`, `brolly_mastodon`, `brolly_solid`. No new dependencies.

**Spec:** the Tasks app's [People and connections](/Users/nk/Projects/tasks-app/docs/superpowers/specs/2026-12-07-people-and-connections-design.md), section "Brolly changes", BR1–BR6. Decided with nk on 2026-12-07:

- A Tasks connection is a fediverse follow.
- One Solid sign-in works on every Brolly feature.
- Follows are member data: in the pod, exportable, published as collections.
- BR4 uses `solid:webid` on the actor and `foaf:account` on the profile.

This work is local-only. `FEDERATION_ENABLED` stays false, and nothing here signs or receives remote activities.

---

## SPEC CONFLICT notes (read before starting)

1. **AppState in test harnesses.** Each integration test file builds `AppState` as a literal. Uncommitted work in the main checkout (stage 4b, `member_locks`) is adding a field to every one of them. **Resolution:** this plan adds no `AppState` field. The one new test file, `server/tests/social_graph.rs`, copies its `AppState` literal from `server/tests/federation_flows.rs` **as it is at HEAD when the task runs**, whatever fields that has by then.
2. **"Accept is delivered" vs. "recipients are every follower".** `outbox::recipients` sends every activity to all of the author's followers as well as its target. An `Accept`, `Reject` or `Undo` of a `Follow` must not reach third parties: "alice accepted bob" is not a post. **Resolution:** Task 2.2 routes those three types to their target alone.
3. **`follows::remove` writes both halves into one store.** It is wrong for two pods, and nothing calls it outside tests. **Resolution:** Task 2.1 deletes it. The edge model drops each side in its own pod.
4. **A Solid token's scopes.** Mastodon handlers check `oauth::has_scope(&grant.scopes, …)`. A Solid token has `webid` scope, not Mastodon's. **Resolution, per the one-sign-in decision:** a verified local Solid session gets a synthetic `Grant` with `read write follow push`. ADR 0025 (Task 5.1) records that any Solid app the member signs in to can then act socially.

## Choices this plan pins

| Question | Answer |
|---|---|
| Edge storage | In the owner's `{actor}#social` graph. Membership, as now: `<owner> as:followers <x>`, `<owner> as:following <x>`, `<owner> brolly:pendingFollower <x>`, plus new `<owner> brolly:requestedFollow <x>`. Per edge, about `<x>` in the same graph: `brolly:{role}Since "RFC 3339"` and `brolly:{role}Via <follow activity id>`, with `role` ∈ `follower`, `following`, `pending`, `requested`. Namespace `https://brolly.id/ns#`, as `PENDING` already uses |
| Edge API | `follows::Role { Follower, Following, Pending, Requested }`; `follows::Edge { actor, since: Option<String>, via: Option<String> }`; `follows::put(w, owner, role, other, since, via)`; `follows::drop(w, owner, role, other)`; `follows::edges(store, owner, role) -> Vec<Edge>` (newest first, undated last, then by IRI); `follows::edge(store, owner, role, other) -> Option<Edge>`. `followers`/`following`/`pending` keep their signatures (sorted IRIs) for delivery |
| Accept routing | An `Accept`/`Reject`'s `object` is the `Follow` id, a string under the follower's `/~/activities/`. `inbox_of_actor_or_note` already resolves that host to the follower's inbox |
| Undo routing | An `Undo`'s `object` is the author's own `Follow` id. `recipients` reads that `Follow` from the author's outbox copy (`collection::read_record`) and routes to its `object`'s inbox |
| Unfollow's Follow id | Read from the follower's own edge (`followingVia` or `requestedVia`) |
| Recursion | Delivering an automatic `Accept` from inside `deliver_locally` calls `deliver` again. It's async recursion, so the inner call is `Box::pin(deliver(…)).await` |
| Mastodon follow responses | The Relationship entity for the target, as after the action. Built by one `relationship(state, viewer, target_user)` |
| Lookup | `GET /api/v1/accounts/lookup?acct=` is public, as in Mastodon. `name` or `name@{base_domain}` finds a local active member; anything else is a 404 |
| Follower lists' paging | `?limit` (default 40, max 80) and `?max_id=<n>`, an offset into the newest-first list. The `Link: <…?max_id=n>; rel="next"` header is opaque to clients |
| Notifications | `GET /api/v1/notifications` answers `follow` (follower edges) and `follow_request` (pending edges) only, newest first. `id` = `"{since}|{role}|{account_id}"`. `types[]` / `exclude_types[]` filter |
| Actor → WebID | `"webid"` in the actor document, with the context term `{"webid": {"@id": "http://www.w3.org/ns/solid/terms#webid", "@type": "@id"}}` |
| WebID → actor | `<#me> foaf:account <actor>`, a ninth reserved position: a whole slot, like `solid:oidcIssuer` |

## House rules that bite here

- Library crates deny `unwrap`/`expect`/`panic`/`println!`. Integration test files start with `#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]`. In-file `mod tests` are already covered by the crate-level attribute; don't add a second.
- **Trunk-based:** this worktree (`/Users/nk/.worktrees/brolly-social`) is detached. Before each commit, `git fetch && git rebase origin/main`. After it, `git push origin HEAD:main`. Every commit is green and deployable. No branches, no PRs.
- **Pre-commit checks**, run before `git commit`:
  `cargo fmt --all && cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings > /tmp/clippy.log 2>&1; echo clippy=$?; ./tools/check-doc-paths.sh; echo docpaths=$?`
- **Database tests need OrbStack's socket.** Prefix them with `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock`. Known flakes: `PoolTimedOut`, and `blob_bytes_count_towards_the_pod_quota`. Re-run the single test before treating either as real.
- **Gate on cargo's own exit status:** `cargo test … > /tmp/x.log 2>&1; echo exit=$?`.
- **The full suite**, at the end of each task: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test --workspace --no-fail-fast > /tmp/full.log 2>&1; echo exit=$?; grep -E "^test .* FAILED" /tmp/full.log | sort -u`.
- **Stage only the files the task names.** Never `git add -A`.
- **Commit messages:** a conventional prefix, a body saying why, and the trailer `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

---

## Chunk 1: One sign-in (BR1)

### Task 1.1: The social test harness

**Files:**
- Create: `server/tests/social_graph.rs`

- [ ] **Step 1: Write the harness and one smoke test**

Start the file with exactly this header. The helpers land a task or more before their first use, and clippy runs with `-D warnings`, so the file allows dead code:

```rust
//! The social graph (BR1–BR6 of the Tasks app's People spec): one Solid
//! sign-in on the social surface, the Follow → Accept lifecycle, the
//! Mastodon endpoints over it, and the WebID ↔ actor link.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
// Helpers land before the tests that first use them.
#![allow(dead_code)]

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use brolly_activitypub::follows::{self, Role};
use brolly_identity::db;
use brolly_server::{AppState, app};
use brolly_store::StoreManager;
use http_body_util::BodyExt;
use p256::ecdsa::SigningKey;
use p256::ecdsa::signature::Signer;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;
use uuid::Uuid;
```

`Role` and `follows::edge` arrive in Task 2.1. Until then, leave `use brolly_activitypub::follows::{self, Role};` out, and add it in Task 2.1.

Copy `BASE`, `PASSWORD`, `Harness`, `harness()`, `login`, `publish`, `user`, `pod`, `actor` and `inbox_of` from `server/tests/federation_flows.rs`, with the `AppState` literal exactly as that file has it at HEAD. Keep the members `alice`, `bob` and `mallory`. Then add the Solid-token and API helpers:

```rust
/// One client key per test run; the token is bound to it.
fn client_key() -> SigningKey {
    SigningKey::from_slice(&[9u8; 32]).unwrap()
}

fn jkt(key: &SigningKey) -> String {
    let sec1 = key.verifying_key().to_sec1_bytes();
    brolly_identity::dpop::thumbprint(&brolly_identity::dpop::PublicJwk {
        kty: "EC".into(),
        crv: "P-256".into(),
        x: B64.encode(&sec1[1..33]),
        y: B64.encode(&sec1[33..65]),
    })
}

fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

/// A DPoP proof, as `solid_token_access.rs` builds one.
fn dpop_proof(key: &SigningKey, method: &str, url: &str, ath: Option<&str>) -> String {
    let sec1 = key.verifying_key().to_sec1_bytes();
    let header = json!({
        "alg": "ES256", "typ": "dpop+jwt",
        "jwk": {"kty": "EC", "crv": "P-256", "x": B64.encode(&sec1[1..33]), "y": B64.encode(&sec1[33..65])},
    });
    let mut claims = json!({"htm": method, "htu": url, "jti": Uuid::new_v4().to_string(), "iat": now()});
    if let Some(ath) = ath {
        claims["ath"] = json!(ath);
    }
    let signed = format!(
        "{}.{}",
        B64.encode(serde_json::to_vec(&header).unwrap()),
        B64.encode(serde_json::to_vec(&claims).unwrap())
    );
    let signature: p256::ecdsa::Signature = key.sign(signed.as_bytes());
    format!("{signed}.{}", B64.encode(signature.to_bytes()))
}

impl Harness {
    /// A Solid access token our issuer minted for `webid`, bound to `client_key()`.
    fn solid_token(&self, webid: &str) -> String {
        brolly_solid::oidc::tokens::issue_access(
            &self.state.provider_key,
            &format!("https://{BASE}"),
            webid,
            "https://tasks.example/client",
            "openid webid offline_access",
            &jkt(&client_key()),
            now(),
        )
        .unwrap()
    }

    /// Call the Mastodon API on the apex as `username`, with a Solid token and its proof.
    async fn api(&self, method: &str, path_and_query: &str, username: &str, body: Option<Value>) -> (StatusCode, Value, axum::http::HeaderMap) {
        let token = self.solid_token(&brolly_identity::webid::webid(username, BASE));
        let path = path_and_query.split('?').next().unwrap();
        let url = format!("https://{BASE}{path}");
        let proof = dpop_proof(&client_key(), method, &url, Some(&B64.encode(Sha256::digest(token.as_bytes()))));
        let mut request = Request::builder()
            .method(method)
            .uri(path_and_query)
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("DPoP {token}"))
            .header("dpop", proof);
        let body = match body {
            Some(json) => {
                request = request.header(header::CONTENT_TYPE, "application/json");
                Body::from(json.to_string())
            }
            None => Body::empty(),
        };
        let response = self.router.clone().oneshot(request.body(body).unwrap()).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::String(String::from_utf8_lossy(&bytes).into()));
        (status, value, headers)
    }

    fn account_id(&self, username: &str) -> String {
        brolly_mastodon::translate::encode_account_id(self.ids[username])
    }

    /// Lock or unlock a member's account, as the profile form would.
    fn set_locked(&self, username: &str, locked: bool) {
        let webid = brolly_identity::webid::webid(username, BASE);
        let document = brolly_identity::webid::profile_document(username, BASE);
        self.pod(username)
            .write(|w| {
                let mut profile = brolly_solid::profile::read(&*w, &webid, &document);
                profile.locked = locked;
                brolly_solid::profile::write(w, &webid, &document, &profile)
            })
            .unwrap();
    }
}

#[tokio::test]
async fn the_harness_signs_alice_in_with_a_solid_session() {
    let h = harness().await;
    let (status, body) = h.publish("alice", &h.login("alice").await, &json!({"type": "Note", "content": "hi"})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}
```

Every token `solid_token` mints is bound to `client_key()`, so callers pass `&client_key()` to `dpop_proof`. Before writing `set_locked`, check `brolly_solid::profile`'s writer name: it's whatever `mastodon_api::update_credentials` (~line 1108) calls to store `profile.locked`. Use that function, and fix the call to match if its name differs.

Add any test dependencies (`p256`, `sha2`, `base64`) to `server/Cargo.toml`'s `[dev-dependencies]` only if they're missing. `pod_http.rs` already uses all three, so they should be there.

- [ ] **Step 2: Run it**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test social_graph > /tmp/t.log 2>&1; echo exit=$?`
Expected: `exit=0`.

- [ ] **Step 3: Pre-commit checks, then commit**

Run the pre-commit line from House rules; expect `clippy=0` and `docpaths=0`.

```bash
git add server/tests/social_graph.rs
git commit -m "test(social): a harness that signs members in with Solid sessions

The social graph work (BR1-BR6) is tested from one file: members, an
outbox, and the Mastodon API called with DPoP-bound Solid tokens.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git fetch && git rebase origin/main && git push origin HEAD:main
```

### Task 1.2: The Mastodon API accepts a Solid session

**Files:**
- Modify: `server/src/mastodon_api.rs` (`authenticated` and all 14 call sites)
- Modify: `server/src/pod.rs` (only if `Caller`/`subject_for` aren't reachable from `mastodon_api`: they are `pub(crate)`, which is enough)
- Test: `server/tests/social_graph.rs`

- [ ] **Step 1: Write the failing tests**

```rust
// --- BR1: one sign-in -------------------------------------------------------

#[tokio::test]
async fn a_solid_session_works_on_the_mastodon_api() {
    let h = harness().await;
    let (status, body, _) = h.api("GET", "/api/v1/accounts/verify_credentials", "alice", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["username"], "alice");
}

#[tokio::test]
async fn a_solid_token_without_its_proof_is_refused() {
    let h = harness().await;
    let token = h.solid_token(&brolly_identity::webid::webid("alice", BASE));
    let response = h.router.clone().oneshot(
        Request::builder().method("GET").uri("/api/v1/accounts/verify_credentials")
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("DPoP {token}"))
            .body(Body::empty()).unwrap(),
    ).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_solid_token_for_a_webid_we_do_not_host_is_refused() {
    let h = harness().await;
    let token = h.solid_token("https://elsewhere.example/carol#me");
    let url = format!("https://{BASE}/api/v1/accounts/verify_credentials");
    let proof = dpop_proof(&client_key(), "GET", &url, Some(&B64.encode(Sha256::digest(token.as_bytes()))));
    let response = h.router.clone().oneshot(
        Request::builder().method("GET").uri("/api/v1/accounts/verify_credentials")
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("DPoP {token}"))
            .header("dpop", proof)
            .body(Body::empty()).unwrap(),
    ).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "only a local member may act socially");
}
```

- [ ] **Step 2: Run them to see them fail**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test social_graph -- solid > /tmp/t.log 2>&1; echo exit=$?; grep -E "test .*(ok|FAILED)" /tmp/t.log`
Expected: `a_solid_session_works_on_the_mastodon_api` FAILS with 401. The other two pass already.

- [ ] **Step 3: Implement**

In `server/src/mastodon_api.rs`, replace `authenticated` with:

```rust
/// What a verified Solid session may do here: everything a Mastodon app
/// granted every scope could (ADR 0025). One sign-in is the decision; a
/// narrower grant would make the member log in twice for the same account.
const SOLID_SCOPES: &str = "read write follow push";
/// Stands in for the Mastodon app a bearer grant names.
const SOLID_CLIENT: &str = "solid-oidc";

/// Resolve the request's credential to the member holding it.
///
/// A Mastodon bearer token, as before; or a DPoP-bound Solid-OIDC token with
/// its proof, verified by `pod::subject_for`, for a **local, active member**
/// only. A linked or foreign WebID verifies there as a remote subject with no
/// account here, and is refused: the social surface acts *as* an account.
///
/// Credential parsing goes through `identity::extract` — the only place in the
/// workspace permitted to read an `Authorization` header, enforced by
/// `tests/architecture.rs`.
async fn authenticated(
    state: &AppState,
    headers: &HeaderMap,
    method: &Method,
    uri: &Uri,
) -> Option<(User, Grant)> {
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok());
    match extract::credential(authorization, None)? {
        brolly_identity::Credential::Bearer(token) => {
            let grant = oauth::verify_token(&state.pool, &token).await.ok()??;
            let user = db::find_by_id(&state.pool, grant.user_id).await.ok()??;
            user.is_active().then_some((user, grant))
        }
        brolly_identity::Credential::Dpop { .. } => solid_member(state, headers, method, uri).await,
        _ => None,
    }
}

/// A verified Solid session's member, with the grant ADR 0025 gives it.
async fn solid_member(
    state: &AppState,
    headers: &HeaderMap,
    method: &Method,
    uri: &Uri,
) -> Option<(User, Grant)> {
    // The proof's `htu` is the apex URL without its query (RFC 9449 §4.3):
    // the Client API is apex-only (`wrong_host`).
    let url = format!("https://{}{}", state.base_domain, uri.path());
    let caller = crate::pod::subject_for(state, headers, method, &url).await.ok()?;
    if caller.subject.via != brolly_identity::Via::SolidDpop {
        return None;
    }
    let user_id = caller.subject.user_id?;
    let user = db::find_by_id(&state.pool, user_id).await.ok()??;
    user.is_active().then(|| {
        (
            user,
            Grant {
                user_id,
                client_id: SOLID_CLIENT.to_string(),
                scopes: SOLID_SCOPES.to_string(),
            },
        )
    })
}
```

Add `use axum::http::{Method, Uri};`.

Then give every handler that calls `authenticated` (12 functions, 13 calls) two more extractors, `method: Method, uri: Uri`, placed before any body extractor (`Json`, `Multipart`, `Form`), because axum requires the body extractor last. Pass them on as `authenticated(&state, &headers, &method, &uri)`. The callers are `verify_credentials`, `relationships`, `home_timeline`, `create_status`, `delete_status`, `upload_media`, `get_media`, `update_media`, `update_credentials`, `follow_requests`, `resolve_request` (through `authorize_follow` and `reject_follow`), and the `EMPTY_READS` closure. Find them all with `grep -n "authenticated(" server/src/mastodon_api.rs`. `resolve_request` takes `method` and `uri` as parameters from its two callers.

If `tests/architecture.rs` lists the files allowed to read `AUTHORIZATION`, `mastodon_api.rs` is already on that list. Don't read the header anywhere new.

`mastodon_api::subject_for` (~line 468) builds the `Subject` that media writes go through WAC with. It hard-codes `Via::MastodonBearer`. Make it say what the grant came from, so the audit trail stays true:

```rust
        if grant.client_id == SOLID_CLIENT { brolly_identity::Via::SolidDpop } else { brolly_identity::Via::MastodonBearer },
```

`Via` is re-exported at `brolly_identity::Via` (`identity/src/lib.rs`), so write `brolly_identity::Via::SolidDpop` in `solid_member` as well.

- [ ] **Step 4: Run the tests**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test social_graph --test mastodon_api --test mastodon_compose --test mastodon_profile_flags --test mastodon_oauth_flow > /tmp/t.log 2>&1; echo exit=$?`
Expected: `exit=0`. Bearer tokens still work.

- [ ] **Step 5: Pre-commit checks, then commit**

```bash
git add server/src/mastodon_api.rs server/tests/social_graph.rs
git commit -m "feat(mastodon): a Solid session works on the Client API (BR1)

One sign-in: a DPoP-bound Solid-OIDC token, verified with its proof, acts
as its local member on every Mastodon route. Linked and foreign WebIDs
are refused; bearer tokens are unchanged. ADR 0025 follows.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git fetch && git rebase origin/main && git push origin HEAD:main
```

### Task 1.3: The outbox accepts a Solid session

**Files:**
- Modify: `server/src/outbox.rs` (`publish`)
- Test: `server/tests/social_graph.rs`

- [ ] **Step 1: Write the failing tests**

```rust
impl Harness {
    /// POST to a member's outbox with a Solid session.
    async fn publish_solid(&self, username: &str, as_user: &str, activity: &Value) -> (StatusCode, Value) {
        let token = self.solid_token(&brolly_identity::webid::webid(as_user, BASE));
        let url = format!("https://{username}.{BASE}/outbox");
        let proof = dpop_proof(&client_key(), "POST", &url, Some(&B64.encode(Sha256::digest(token.as_bytes()))));
        let response = self.router.clone().oneshot(
            Request::builder().method("POST").uri("/outbox")
                .header(header::HOST, format!("{username}.{BASE}"))
                .header(header::CONTENT_TYPE, "application/activity+json")
                .header(header::AUTHORIZATION, format!("DPoP {token}"))
                .header("dpop", proof)
                .body(Body::from(activity.to_string())).unwrap(),
        ).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::String(String::from_utf8_lossy(&bytes).into())))
    }
}

#[tokio::test]
async fn a_solid_session_publishes_to_its_own_outbox() {
    let h = harness().await;
    let (status, body) = h.publish_solid("alice", "alice", &json!({"type": "Note", "content": "hi"})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn a_solid_session_cannot_publish_to_someone_elses_outbox() {
    let h = harness().await;
    let (status, _) = h.publish_solid("alice", "mallory", &json!({"type": "Note", "content": "hi"})).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}
```

- [ ] **Step 2: Run them to see them fail**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test social_graph -- outbox > /tmp/t.log 2>&1; echo exit=$?`
Expected: both fail with 401 ("log in to publish"); the second expects 403.

- [ ] **Step 3: Implement**

In `outbox::publish`, add `method: Method` to the extractors, before `body`, and `Method` to the `axum::http` import. Replace the `session_user` lookup with:

```rust
    let Some(caller) = publisher(&state, &headers, &method, &username).await else {
        return (StatusCode::UNAUTHORIZED, "log in to publish").into_response();
    };
```

and add:

```rust
/// Who is publishing: a Solid session's local member (BR1), or the browser
/// session as before. A presented `Authorization` header is never downgraded
/// to the cookie.
async fn publisher(state: &AppState, headers: &HeaderMap, method: &Method, username: &str) -> Option<User> {
    if !headers.contains_key(header::AUTHORIZATION) {
        return session_user(state, headers).await;
    }
    // The proof's `htu` is the outbox as the instance names it, as
    // `pod.rs` builds its URLs, not the raw Host (which may carry a port).
    let url = format!("https://{username}.{}/outbox", state.base_domain);
    let caller = crate::pod::subject_for(state, headers, method, &url).await.ok()?;
    if caller.subject.via != brolly_identity::Via::SolidDpop {
        return None;
    }
    let user = db::find_by_id(&state.pool, caller.subject.user_id?).await.ok()??;
    user.is_active().then_some(user)
}
```

The existing `caller.username != username` check then refuses Mallory (403).

- [ ] **Step 4: Run the tests**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test social_graph --test federation_flows > /tmp/t.log 2>&1; echo exit=$?`
Expected: `exit=0`.

- [ ] **Step 5: Pre-commit checks, the full suite, then commit**

```bash
git add server/src/outbox.rs server/tests/social_graph.rs
git commit -m "feat(outbox): a Solid session publishes to its own outbox (BR1)

The outbox took only the browser cookie, so a Solid app could not follow
anyone. It now takes a DPoP-bound Solid session for its own member too.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git fetch && git rebase origin/main && git push origin HEAD:main
```

---

## Chunk 2: The follow lifecycle (BR5, BR2)

### Task 2.1: Follows are dated edges (BR5)

**Files:**
- Modify: `adapters/activitypub/src/follows.rs`
- Modify (callers): `server/src/outbox.rs`, `server/src/mastodon_api.rs`, `server/tests/federation_flows.rs`, `server/tests/pod_http.rs` (~lines 5613, 5667), `server/tests/mastodon_compose.rs` (~lines 768, 1175, 1180). Confirm the list with `grep -rn "follows::\(record\|approve\|reject\|remove\)" server adapters`, and stage exactly the files it prints.
- Test: `server/tests/social_graph.rs` gains `use brolly_activitypub::follows::{self, Role};`

- [ ] **Step 1: Write the failing unit tests** in `follows.rs`'s `mod tests`. Replace `an_unfollow_removes_both_sides`, which tested the one-store `remove` that's going away:

```rust
    const T1: &str = "2026-12-07T10:00:00Z";
    const T2: &str = "2026-12-07T11:00:00Z";
    const VIA: &str = "https://bob.brolly.test/~/activities/1";

    #[test]
    fn an_edge_keeps_its_time_and_its_follow() {
        let (_dir, store) = store();
        store.write(|w| put(w, ALICE, Role::Follower, BOB, T1, Some(VIA))).expect("put");
        let edge = edge(&store.read_store(), ALICE, Role::Follower, BOB).expect("edge");
        assert_eq!(edge.since.as_deref(), Some(T1));
        assert_eq!(edge.via.as_deref(), Some(VIA));
        assert_eq!(followers(&store.read_store(), ALICE), vec![BOB.to_string()]);
    }

    #[test]
    fn edges_list_newest_first() {
        const CAROL: &str = "https://carol.brolly.test/actor";
        let (_dir, store) = store();
        store.write(|w| put(w, ALICE, Role::Follower, BOB, T1, None)).expect("bob");
        store.write(|w| put(w, ALICE, Role::Follower, CAROL, T2, None)).expect("carol");
        let actors: Vec<String> = edges(&store.read_store(), ALICE, Role::Follower).into_iter().map(|e| e.actor).collect();
        assert_eq!(actors, vec![CAROL.to_string(), BOB.to_string()]);
    }

    #[test]
    fn dropping_an_edge_takes_its_time_and_follow_with_it() {
        let (_dir, store) = store();
        store.write(|w| put(w, ALICE, Role::Pending, BOB, T1, Some(VIA))).expect("put");
        store.write(|w| drop(w, ALICE, Role::Pending, BOB)).expect("drop");
        assert!(edge(&store.read_store(), ALICE, Role::Pending, BOB).is_none());
        assert!(pending(&store.read_store(), ALICE).is_empty());
        let left = store.read_store()
            .quads_for_pattern(Some((&NamedOrBlankNode::NamedNode(iri(BOB))).into()), None, None, Some(GraphNameRef::NamedNode(graph_for(ALICE).as_ref())))
            .count();
        assert_eq!(left, 0, "the edge's time and follow must not outlive it");
    }

    #[test]
    fn roles_are_independent_even_between_the_same_two_actors() {
        // Alice follows Bob, and Bob follows Alice: in Alice's graph, Bob is
        // both a follower and someone she follows, with different times.
        let (_dir, store) = store();
        store.write(|w| put(w, ALICE, Role::Follower, BOB, T1, None)).expect("follower");
        store.write(|w| put(w, ALICE, Role::Following, BOB, T2, None)).expect("following");
        assert_eq!(edge(&store.read_store(), ALICE, Role::Follower, BOB).unwrap().since.as_deref(), Some(T1));
        assert_eq!(edge(&store.read_store(), ALICE, Role::Following, BOB).unwrap().since.as_deref(), Some(T2));
        store.write(|w| drop(w, ALICE, Role::Following, BOB)).expect("drop");
        assert!(edge(&store.read_store(), ALICE, Role::Follower, BOB).is_some());
    }

    #[test]
    fn requested_follows_are_not_following() {
        let (_dir, store) = store();
        store.write(|w| put(w, BOB, Role::Requested, ALICE, T1, Some(VIA))).expect("put");
        assert!(following(&store.read_store(), BOB).is_empty());
        assert_eq!(edges(&store.read_store(), BOB, Role::Requested).len(), 1);
    }
```

Update the remaining existing tests to `put(w, followee, Role::Follower, follower, T1, None)` in place of `record(w, follower, followee)`.

- [ ] **Step 2: Run them to see them fail**

Run: `cargo test -p brolly-activitypub follows > /tmp/t.log 2>&1; echo exit=$?`
Expected: compile errors (`put`, `Role`, `edges` don't exist).

- [ ] **Step 3: Implement**

In `follows.rs`, keep `AS_FOLLOWERS`, `AS_FOLLOWING`, `graph_for`, `iri`, `objects`, `followers`, `following` and `pending`. Replace `record`, `record_following`, `record_request`, `approve`, `reject`, `drop_request` and `remove` with:

```rust
const NS: &str = "https://brolly.id/ns#";

/// Which edge an actor holds in an owner's social graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// They follow the owner.
    Follower,
    /// The owner follows them.
    Following,
    /// They asked to follow the owner, whose account is locked.
    Pending,
    /// The owner asked to follow them and has no answer yet.
    Requested,
}

impl Role {
    /// The membership predicate, `<owner> P <other>`. The two AS2 ones are
    /// what the collections publish (BR2 (6)); the other two are ours.
    fn membership(self) -> String {
        match self {
            Role::Follower => AS_FOLLOWERS.to_string(),
            Role::Following => AS_FOLLOWING.to_string(),
            Role::Pending => PENDING.to_string(),
            Role::Requested => format!("{NS}requestedFollow"),
        }
    }
    fn name(self) -> &'static str {
        match self {
            Role::Follower => "follower",
            Role::Following => "following",
            Role::Pending => "pending",
            Role::Requested => "requested",
        }
    }
    /// `<other> brolly:{role}Since "time"`: when this edge began.
    fn since(self) -> String {
        format!("{NS}{}Since", self.name())
    }
    /// `<other> brolly:{role}Via <follow>`: the Follow that made it.
    fn via(self) -> String {
        format!("{NS}{}Via", self.name())
    }
}

/// One edge: the other actor, when it began, and the Follow behind it.
/// `since` and `via` are absent on edges recorded before BR5.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edge {
    pub actor: String,
    pub since: Option<String>,
    pub via: Option<String>,
}

/// Record an edge in `owner`'s graph. Idempotent: a Follow re-sent after a
/// missed Accept replaces the edge rather than adding a second.
pub fn put(
    w: &mut PodWrite<'_>,
    owner: &str,
    role: Role,
    other: &str,
    since: &str,
    via: Option<&str>,
) -> Result<(), StoreError> {
    drop(w, owner, role, other)?;
    let graph = GraphName::NamedNode(graph_for(owner));
    let them = NamedOrBlankNode::NamedNode(iri(other));
    let mut quads = vec![
        Quad::new(
            NamedOrBlankNode::NamedNode(iri(owner)),
            iri(&role.membership()),
            Term::NamedNode(iri(other)),
            graph.clone(),
        ),
        Quad::new(
            them.clone(),
            iri(&role.since()),
            Term::Literal(Literal::new_simple_literal(since)),
            graph.clone(),
        ),
    ];
    if let Some(via) = via {
        quads.push(Quad::new(them, iri(&role.via()), Term::NamedNode(iri(via)), graph));
    }
    w.insert(&quads)
}

/// Remove an edge and its time and Follow. A no-op when there is none.
pub fn drop(w: &mut PodWrite<'_>, owner: &str, role: Role, other: &str) -> Result<(), StoreError> {
    let graph = graph_for(owner);
    let them = NamedOrBlankNode::NamedNode(iri(other));
    let mut doomed: Vec<Quad> = vec![Quad::new(
        NamedOrBlankNode::NamedNode(iri(owner)),
        iri(&role.membership()),
        Term::NamedNode(iri(other)),
        GraphName::NamedNode(graph.clone()),
    )];
    for predicate in [role.since(), role.via()] {
        doomed.extend(
            (&*w)
                .quads_for_pattern(
                    Some((&them).into()),
                    Some(iri(&predicate).as_ref()),
                    None,
                    Some(GraphNameRef::NamedNode(graph.as_ref())),
                )
                .filter_map(Result::ok),
        );
    }
    w.remove_quads(&doomed)
}

/// One edge, if `owner` holds it.
pub fn edge(store: &impl PodRead, owner: &str, role: Role, other: &str) -> Option<Edge> {
    objects(store, owner, &role.membership())
        .contains(&other.to_string())
        .then(|| Edge {
            actor: other.to_string(),
            since: literal(store, owner, other, &role.since()),
            via: named(store, owner, other, &role.via()),
        })
}

/// Every edge of a role, newest first; undated edges last, then by IRI.
pub fn edges(store: &impl PodRead, owner: &str, role: Role) -> Vec<Edge> {
    let mut out: Vec<Edge> = objects(store, owner, &role.membership())
        .into_iter()
        .filter_map(|other| edge(store, owner, role, &other))
        .collect();
    out.sort_by(|a, b| b.since.cmp(&a.since).then_with(|| a.actor.cmp(&b.actor)));
    out
}

fn literal(store: &impl PodRead, owner: &str, other: &str, predicate: &str) -> Option<String> {
    first_object(store, owner, other, predicate).and_then(|t| match t {
        Term::Literal(l) => Some(l.value().to_string()),
        _ => None,
    })
}

fn named(store: &impl PodRead, owner: &str, other: &str, predicate: &str) -> Option<String> {
    first_object(store, owner, other, predicate).and_then(|t| match t {
        Term::NamedNode(n) => Some(n.as_str().to_string()),
        _ => None,
    })
}

fn first_object(store: &impl PodRead, owner: &str, other: &str, predicate: &str) -> Option<Term> {
    let graph = graph_for(owner);
    store
        .quads_for_pattern(
            Some((&NamedOrBlankNode::NamedNode(iri(other))).into()),
            Some(iri(predicate).as_ref()),
            None,
            Some(GraphNameRef::NamedNode(graph.as_ref())),
        )
        .filter_map(Result::ok)
        .map(|q| q.object)
        .next()
}
```

`(&*w).quads_for_pattern` relies on `PodWrite` implementing `PodRead`, which `outbox.rs` already uses (`brolly_solid::profile::read(&*w, …)`). If `drop` clashes with the prelude's `drop` in callers, call it as `follows::drop`. Add `Literal` to the `oxigraph::model` import. `pending()` now reads `Role::Pending.membership()` and is otherwise unchanged.

**An edge clock.** `outbox::now()` formats with `Rfc3339`, which trims trailing fraction zeros, so its values don't sort as text. `now()` is also the inbox's `RECEIVED_AT` sort key, so leave it alone. Add a fixed-width clock for edges in `outbox.rs`:

```rust
/// When a follow edge begins (BR5): UTC, nine fraction digits, fixed width,
/// so edges sort newest-first as plain text. `now()` trims trailing zeros,
/// which is right for what it stamps and wrong for sorting.
pub(crate) fn edge_now() -> String {
    const EDGE_FORMAT: &[time::format_description::BorrowedFormatItem<'static>] = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:9]Z"
    );
    time::OffsetDateTime::now_utc().format(EDGE_FORMAT).unwrap_or_else(|_| now())
}
```

`time::format_description::parse` is deprecated in the locked `time` 0.3.55, and clippy denies the warning, so use the compile-time macro, as `store/src/resources.rs` does. Give `server/Cargo.toml`'s `time` dependency (line 43) `features = ["macros", "formatting"]` explicitly; today the server gets `macros` only through feature unification. Add `server/Cargo.toml` to this task's `git add`.

Every `follows::put` in the server takes `&edge_now()` as its `since`. The follows unit tests use their fixed `T1` and `T2`.

Then update callers to the edge API, **keeping today's behaviour**. Task 2.2 changes the behaviour; this task only changes the storage.

- `outbox.rs` `deliver`: `record_following(w, actor, target)` becomes `follows::put(w, actor, Role::Following, target, &edge_now(), activity["id"].as_str())`.
- `outbox.rs` `deliver_locally`: `record_request(w, follower, target)` becomes `follows::put(w, target, Role::Pending, follower, &edge_now(), activity["id"].as_str())`; `record(w, follower, target)` becomes `follows::put(w, target, Role::Follower, follower, &edge_now(), activity["id"].as_str())`.
- **Fix a bug in that same block.** A `Follow` reaches the author's followers as well as its object (`recipients`), and today each of them records the follow in its own pod, under the followee's graph. Guard the block so only the followee records it: add `&& target == webid::actor(&user.username, &state.base_domain)` to its `if let` chain. Add this test to `social_graph.rs`:

```rust
#[tokio::test]
async fn a_follow_is_recorded_only_by_the_member_it_names() {
    let h = harness().await;
    let cookie = h.login("alice").await;
    h.publish("bob", &h.login("bob").await, &json!({"type": "Follow", "object": actor("alice")})).await;
    // Bob follows alice, so alice's Follow of mallory reaches bob as well.
    h.publish("alice", &cookie, &json!({"type": "Follow", "object": actor("mallory")})).await;
    assert!(follows::edges(&h.pod("bob").read_store(), &actor("mallory"), Role::Follower).is_empty(),
        "bob's pod must not record a follow of mallory");
}
```

- `mastodon_api.rs` `resolve_request`: `approve` becomes: read `let pending = follows::edge(&pod.read_store(), &actor, Role::Pending, &follower);` before the write, then in the write `follows::drop` it and `follows::put(w, &actor, Role::Follower, &follower, &crate::outbox::edge_now(), pending.as_ref().and_then(|e| e.via.as_deref()))`. `reject` becomes `follows::drop(w, &actor, Role::Pending, &follower)`.
- The test files that call the old functions: `record(w, follower, followee)` becomes `follows::put(w, followee, Role::Follower, follower, "2026-01-01T00:00:00.000000000Z", None)`, and likewise for the others.

- [ ] **Step 4: Run the tests**

Run: `cargo test -p brolly-activitypub > /tmp/t.log 2>&1; echo exit=$?` and then `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test federation_flows --test mastodon_profile_flags --test mastodon_compose --test pod_http --test social_graph > /tmp/t2.log 2>&1; echo exit=$?`
Expected: both `exit=0`.

- [ ] **Step 5: Pre-commit checks, the full suite, then commit**

```bash
git add adapters/activitypub/src/follows.rs server/src/outbox.rs server/src/mastodon_api.rs server/Cargo.toml server/tests/social_graph.rs server/tests/federation_flows.rs server/tests/pod_http.rs server/tests/mastodon_compose.rs
git commit -m "feat(activitypub): follows are dated edges, each with its Follow (BR5)

A follow, a follower, a request and an outgoing request are now edges in
the owner's #social graph with the time they began and the Follow that
made them. Lists can be newest first and paged, an unfollow can name its
Follow, and the times travel in the export. Behaviour is unchanged.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git fetch && git rebase origin/main && git push origin HEAD:main
```

### Task 2.2: Follow, Accept, Reject (BR2 (1)–(3), (6))

**Files:**
- Modify: `server/src/outbox.rs` (`as_activity`'s `ACTIVITY_TYPES`, `deliver`, `recipients`, `deliver_locally`)
- Modify: `server/src/mastodon_api.rs` (`resolve_request` delivers `Accept`/`Reject`)
- Test: `server/tests/social_graph.rs`
- Modify: `server/tests/federation_flows.rs`. The automatic Accept is published from the followee's outbox, so three tests that assert a member's outbox is exactly `[create]` or empty now also see an `Accept`:
  - `a_delete_of_your_own_note_removes_every_copy` (~lines 853–856, 892–895);
  - `a_create_embedding_another_members_acl_is_refused_at_both_ends` (~1272–1275);
  - `a_delete_of_an_embedded_tombstone_removes_the_note_everywhere` (~1191).

  In each, compare only the outbox's non-`Accept` members, through a helper added to that file:

```rust
/// A member's outbox without the Accepts it sent automatically (BR2): the
/// assertions here are about posts.
fn posts_in_outbox(h: &Harness, username: &str) -> Vec<String> {
    let read = h.pod(username).read_store();
    brolly_store::collection::members(&read, &outbox_of(username))
        .into_iter()
        .filter(|id| inbox::read_activity(&read, id).is_none_or(|a| a["type"] != "Accept"))
        .collect()
}
```

  Use it in place of the raw `members(…)` call in those assertions. `a_follow_is_delivered_and_recorded_on_both_sides` keeps passing as is: alice is unlocked, so the automatic Accept makes bob following.

- [ ] **Step 1: Write the failing tests**

```rust
// --- BR2: the follow lifecycle -------------------------------------------------

fn has(h: &Harness, owner: &str, role: Role, other: &str) -> bool {
    follows::edge(&h.pod(owner).read_store(), &actor(owner), role, &actor(other)).is_some()
}

#[tokio::test]
async fn following_an_unlocked_account_is_accepted_at_once() {
    let h = harness().await;
    h.publish_solid("bob", "bob", &json!({"type": "Follow", "object": actor("alice")})).await;
    assert!(has(&h, "alice", Role::Follower, "bob"));
    assert!(has(&h, "bob", Role::Following, "alice"), "alice's Accept should have reached bob");
    assert!(!has(&h, "bob", Role::Requested, "alice"));
}

#[tokio::test]
async fn following_a_locked_account_waits_as_a_request() {
    let h = harness().await;
    h.set_locked("alice", true);
    h.publish_solid("bob", "bob", &json!({"type": "Follow", "object": actor("alice")})).await;
    assert!(has(&h, "alice", Role::Pending, "bob"));
    assert!(has(&h, "bob", Role::Requested, "alice"));
    assert!(!has(&h, "bob", Role::Following, "alice"), "bob must not count as following before alice approves");
    assert!(follows::following(&h.pod("bob").read_store(), &actor("bob")).is_empty(), "the published /following must not list a request");
}

#[tokio::test]
async fn approving_a_request_tells_the_follower() {
    let h = harness().await;
    h.set_locked("alice", true);
    h.publish_solid("bob", "bob", &json!({"type": "Follow", "object": actor("alice")})).await;
    assert!(has(&h, "bob", Role::Requested, "alice") && !has(&h, "bob", Role::Following, "alice"));
    let (status, body, _) = h.api("POST", &format!("/api/v1/follow_requests/{}/authorize", h.account_id("bob")), "alice", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(has(&h, "alice", Role::Follower, "bob"));
    assert!(has(&h, "bob", Role::Following, "alice"));
    assert!(!has(&h, "bob", Role::Requested, "alice"));
}

#[tokio::test]
async fn rejecting_a_request_tells_the_follower() {
    let h = harness().await;
    h.set_locked("alice", true);
    h.publish_solid("bob", "bob", &json!({"type": "Follow", "object": actor("alice")})).await;
    h.api("POST", &format!("/api/v1/follow_requests/{}/reject", h.account_id("bob")), "alice", None).await;
    assert!(!has(&h, "alice", Role::Pending, "bob"));
    assert!(!has(&h, "bob", Role::Requested, "alice"));
    assert!(!has(&h, "bob", Role::Following, "alice"));
}

#[tokio::test]
async fn an_accept_reaches_only_the_follower() {
    // Mallory follows alice; bob then follows alice. Alice's Accept to bob
    // must not land in mallory's inbox: who alice accepts isn't a post.
    let h = harness().await;
    h.publish_solid("mallory", "mallory", &json!({"type": "Follow", "object": actor("alice")})).await;
    h.publish_solid("bob", "bob", &json!({"type": "Follow", "object": actor("alice")})).await;
    let accepts = brolly_activitypub::inbox::timeline(&h.pod("mallory").read_store(), &inbox_of("mallory"), &["Accept"], 10, None);
    assert_eq!(accepts.len(), 1, "mallory should see only her own Accept");
}

#[tokio::test]
async fn a_member_cannot_publish_an_answer_themselves() {
    // Answers come from the server, on approval or at once; a member posting
    // their own Accept would make bob "following" while alice still holds
    // him pending.
    let h = harness().await;
    let (status, _) = h.publish_solid("alice", "alice", &json!({"type": "Accept", "object": format!("https://bob.{BASE}/~/activities/x")})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn an_accept_for_a_follow_nobody_sent_changes_nothing() {
    // Delivered directly, as the server would: an Accept naming a Follow id
    // bob never sent.
    let h = harness().await;
    let alice = h.user("alice").await;
    let accept = json!({
        "type": "Accept",
        "id": format!("https://alice.{BASE}/~/activities/{}", Uuid::new_v4()),
        "actor": actor("alice"),
        "object": format!("https://bob.{BASE}/~/activities/forged"),
    });
    brolly_server::outbox::deliver(&h.state, &alice, &actor("alice"), &accept).await.unwrap();
    assert!(!has(&h, "bob", Role::Following, "alice"));
}
```

- [ ] **Step 2: Run them to see them fail**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test social_graph -- follow accept request answer > /tmp/t.log 2>&1; echo exit=$?; grep -E "test .*(ok|FAILED)" /tmp/t.log`
Expected:
- `following_a_locked_account_waits_as_a_request` and `approving_a_request_tells_the_follower` fail, because bob is recorded as following at once.
- `rejecting_a_request_tells_the_follower` fails on bob's side.
- `an_accept_reaches_only_the_follower` fails because no Accept exists yet (0 ≠ 1).
- `a_member_cannot_publish_an_answer_themselves` fails with 201: today `as_activity` wraps an unknown type as a bare object in a `Create`. It passes once `publish` refuses answers (step 3.1).

- [ ] **Step 3: Implement**

1. In `as_activity`, `ACTIVITY_TYPES` becomes `["Create", "Follow", "Like", "Announce", "Delete", "Undo", "Accept", "Reject"]` (a size-8 array), so the server can build answers. `publish`, the client-facing handler, refuses them before `as_activity`:

```rust
    // Answers to a Follow come from the server: at once for an unlocked
    // account, or on approval through /api/v1/follow_requests.
    if matches!(payload["type"].as_str(), Some("Accept" | "Reject")) {
        return (StatusCode::BAD_REQUEST, "Answer follow requests through /api/v1/follow_requests.").into_response();
    }
```

2. In `deliver`, the follower's side of a `Follow` becomes **requested**, not following:

```rust
    if activity["type"] == "Follow"
        && let Some(target) = activity["object"].as_str()
    {
        let _ = author_pod.write(|w| {
            follows::put(w, actor, Role::Requested, target, &edge_now(), activity["id"].as_str())
        });
    }
```

3. In `recipients`, answers go to their target alone (SPEC CONFLICT 2):

```rust
    // An answer to a Follow is between the two of them; it is not a post for
    // the author's followers.
    if matches!(activity["type"].as_str(), Some("Accept" | "Reject")) {
        return activity["object"]
            .as_str()
            .and_then(|target| inbox_of_actor_or_note(state, target))
            .into_iter()
            .collect();
    }
```

4. In `deliver_locally`, after the existing `Follow` block, which records `Pending` or `Follower` per the lock and now takes `received` as `since` and the Follow's id as `via`, add the automatic `Accept` for an unlocked account. Also handle an arriving `Accept`/`Reject`:

```rust
    // An unlocked account answers a Follow at once (BR2 (2)). The answer is
    // a real Accept, published from the followee's outbox, so it reaches the
    // follower the way every other activity does — and so the follower's
    // side (step below) only ever changes on an Accept.
    if activity["type"] == "Follow"
        && accepted_at_once
        && let Some(follow) = activity["id"].as_str()
    {
        let followee = webid::actor(&user.username, &state.base_domain);
        let base = format!("https://{}.{}", user.username, state.base_domain);
        let accept = as_activity(&json!({"type": "Accept", "object": follow}), &followee, &base, &now());
        if let Err(e) = Box::pin(deliver(state, &user, &followee, &accept)).await {
            tracing::error!(error = ?e, "the automatic Accept failed");
        }
    }

    // An answer arriving at the follower: it names the Follow by id, and only
    // a Follow this member sent, to the answer's actor, counts.
    if let Some(kind @ ("Accept" | "Reject")) = activity["type"].as_str()
        && let Some(follow) = activity["object"].as_str()
        && let Some(answerer) = activity["actor"].as_str()
    {
        let me = webid::actor(&user.username, &state.base_domain);
        let _ = pod.write(|w| {
            let sent = brolly_store::collection::read_record(&*w, follow);
            let ours = sent.as_ref().is_some_and(|f| {
                f["type"] == "Follow" && f["actor"] == me.as_str() && f["object"] == answerer
            });
            if !ours {
                return Ok(());
            }
            let requested = follows::edge(&*w, &me, Role::Requested, answerer);
            follows::drop(w, &me, Role::Requested, answerer)?;
            if kind == "Accept" {
                let via = requested.and_then(|e| e.via);
                follows::put(w, &me, Role::Following, answerer, &edge_now(), via.as_deref().or(Some(follow)))?;
            }
            Ok(())
        });
    }
```

`accepted_at_once` is a `bool` that the existing lock block sets to `!locked` when it records a `Follower` edge. Hoist it out of the `pod.write` closure:

```rust
    let mut accepted_at_once = false;
    if activity["type"] == "Follow" && let … {
        let _ = pod.write(|w| {
            if brolly_solid::profile::read(&*w, &webid, &document).locked {
                follows::put(w, target, Role::Pending, follower, &edge_now(), activity["id"].as_str())
            } else {
                accepted_at_once = true;
                follows::put(w, target, Role::Follower, follower, &edge_now(), activity["id"].as_str())
            }
        });
    }
```

`Pod::write` takes an `FnOnce`, so setting `accepted_at_once` inside it compiles. The `if let` chain keeps Task 2.1's guard (`target` is this member's actor).

**Check that `publish` still compiles before writing tests.** Its future must stay `Send` through the `deliver` → `deliver_locally` → `Box::pin(deliver)` loop. Run `cargo check -p brolly-server` as soon as the `Box::pin` line is in.

**Is the Follow in the follower's own store?** `deliver` stores the author's copy through `inbox::deliver(w, &author_outbox, …)`, which writes each activity in its own graph, named by its id. So `collection::read_record(&*w, follow)` finds it in the follower's pod. Check this with the first test before relying on it.

5. In `mastodon_api::resolve_request`, after the pod write succeeds, publish the answer from the followee:

```rust
    let answer = if approve { "Accept" } else { "Reject" };
    if let Some(follow) = pending.as_ref().and_then(|e| e.via.clone()) {
        let base = format!("https://{}.{}", user.username, state.base_domain);
        let activity = crate::outbox::as_activity_pub(&json!({"type": answer, "object": follow}), &actor, &base);
        if let Err(e) = crate::outbox::deliver(state, &user, &actor, &activity).await {
            tracing::error!(error = ?e, "delivering the {answer} failed");
        }
    }
```

To support that, add `pub(crate) fn as_activity_pub(body, actor, base) -> Value { as_activity(body, actor, base, &now()) }` in `outbox.rs`. `pending` is the `Edge` the approve path read in Task 2.1. Read it before the write in the reject path too.

- [ ] **Step 4: Run the tests**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test social_graph --test federation_flows --test mastodon_profile_flags > /tmp/t.log 2>&1; echo exit=$?`
Expected: `exit=0`.

- [ ] **Step 5: Pre-commit checks, the full suite, then commit**

```bash
git add server/src/outbox.rs server/src/mastodon_api.rs server/tests/social_graph.rs server/tests/federation_flows.rs
git commit -m "feat(activitypub): Follow, then Accept or Reject (BR2)

An outgoing Follow is a request until its Accept arrives: at once from an
unlocked account, on approval from a locked one. Rejecting sends a Reject.
An answer counts only for a Follow its recipient sent to its actor, and
reaches only that follower. /following lists accepted follows only.
Members can't publish answers themselves: /outbox refuses an Accept or
Reject (which also stops a bare {"type":"Reject"} becoming a note).

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git fetch && git rebase origin/main && git push origin HEAD:main
```

### Task 2.3: Undo a Follow, on both sides (BR2 (4), (5))

**Files:**
- Modify: `server/src/outbox.rs` (`deliver`, `recipients`, `deliver_locally`)
- Test: `server/tests/social_graph.rs`

- [ ] **Step 1: Write the failing tests**

```rust
async fn follow(h: &Harness, from: &str, to: &str) -> String {
    let (_, follow) = h.publish_solid(from, from, &json!({"type": "Follow", "object": actor(to)})).await;
    follow["id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn undoing_a_follow_ends_it_in_both_pods() {
    let h = harness().await;
    let id = follow(&h, "bob", "alice").await;
    h.publish_solid("bob", "bob", &json!({"type": "Undo", "object": id})).await;
    assert!(!has(&h, "alice", Role::Follower, "bob"));
    assert!(!has(&h, "bob", Role::Following, "alice"));
}

#[tokio::test]
async fn undoing_a_request_withdraws_it_in_both_pods() {
    let h = harness().await;
    h.set_locked("alice", true);
    let id = follow(&h, "bob", "alice").await;
    h.publish_solid("bob", "bob", &json!({"type": "Undo", "object": id})).await;
    assert!(!has(&h, "alice", Role::Pending, "bob"));
    assert!(!has(&h, "bob", Role::Requested, "alice"));
}

#[tokio::test]
async fn an_undo_reaches_the_followee_even_when_they_do_not_follow_back() {
    // Today the Undo's object (bob's own Follow id) resolves to bob's inbox.
    let h = harness().await;
    let id = follow(&h, "bob", "alice").await;
    h.publish_solid("bob", "bob", &json!({"type": "Undo", "object": id})).await;
    let undos = brolly_activitypub::inbox::timeline(&h.pod("alice").read_store(), &inbox_of("alice"), &["Undo"], 10, None);
    assert_eq!(undos.len(), 1);
}

#[tokio::test]
async fn nobody_can_undo_someone_elses_follow() {
    let h = harness().await;
    let id = follow(&h, "bob", "alice").await;
    h.publish_solid("mallory", "mallory", &json!({"type": "Undo", "object": id})).await;
    assert!(has(&h, "alice", Role::Follower, "bob"));
    assert!(has(&h, "bob", Role::Following, "alice"));
}
```

- [ ] **Step 2: Run them to see them fail**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test social_graph -- undo > /tmp/t.log 2>&1; echo exit=$?`
Expected: the first three fail.

- [ ] **Step 3: Implement**

1. In `recipients`, an `Undo` of the author's own `Follow` goes to that Follow's object:

```rust
    if activity["type"] == "Undo"
        && let Some(follow) = activity["object"].as_str()
        && let Some(sent) = brolly_store::collection::read_record(author_pod, follow)
        && sent["type"] == "Follow"
        && sent["actor"] == actor
        && let Some(followee) = sent["object"].as_str()
    {
        return inbox_of_actor_or_note(state, followee).into_iter().collect();
    }
```

2. In `deliver`, the author's side. Next to the `Follow` block:

```rust
    if activity["type"] == "Undo"
        && let Some(follow) = activity["object"].as_str()
    {
        let _ = author_pod.write(|w| {
            let Some(sent) = brolly_store::collection::read_record(&*w, follow) else { return Ok(()) };
            if sent["type"] != "Follow" || sent["actor"] != actor {
                return Ok(());
            }
            let Some(followee) = sent["object"].as_str() else { return Ok(()) };
            follows::drop(w, actor, Role::Following, followee)?;
            follows::drop(w, actor, Role::Requested, followee)
        });
    }
```

3. In `deliver_locally`, the followee's side. Their inbox holds the Follow, so it is read from the followee's own pod:

```rust
    if activity["type"] == "Undo"
        && let Some(follow) = activity["object"].as_str()
        && let Some(undoer) = activity["actor"].as_str()
    {
        let me = webid::actor(&user.username, &state.base_domain);
        let _ = pod.write(|w| {
            let Some(received_follow) = brolly_store::collection::read_record(&*w, follow) else { return Ok(()) };
            if received_follow["type"] != "Follow" || received_follow["actor"] != undoer || received_follow["object"] != me.as_str() {
                return Ok(());
            }
            follows::drop(w, &me, Role::Follower, undoer)?;
            follows::drop(w, &me, Role::Pending, undoer)
        });
    }
```

Mallory's forged Undo fails the `actor` checks on both sides. `deliver` also refuses an Undo whose `actor` isn't its author (the `Refusal::Actor` path).

- [ ] **Step 4: Run the tests**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test social_graph --test federation_flows > /tmp/t.log 2>&1; echo exit=$?`
Expected: `exit=0`. `an_undo_embedding_a_follow_names_it_by_id` still passes: alice follows bob in that test, so the Undo reaches her either way.

- [ ] **Step 5: Pre-commit checks, the full suite, then commit**

```bash
git add server/src/outbox.rs server/tests/social_graph.rs
git commit -m "feat(activitypub): Undo of a Follow ends it in both pods (BR2)

An Undo used to be stored only as a notification, and it went to the
follower's own inbox. It now reaches the followee, and each side drops
its own edge (follow or request) after checking the Follow is the
undoer's own, sent to them.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git fetch && git rebase origin/main && git push origin HEAD:main
```

---

## Chunk 3: Mastodon endpoints (BR3)

### Task 3.1: Relationships are real

**Files:**
- Modify: `server/src/mastodon_api.rs` (`relationships`; new `relationship` helper)
- Test: `server/tests/social_graph.rs`; `server/tests/mastodon_api.rs::relationships_answers_in_bulk` keeps passing, with every field false for strangers

- [ ] **Step 1: Write the failing test**

```rust
// --- BR3: Mastodon endpoints ---------------------------------------------------

#[tokio::test]
async fn relationships_say_who_follows_whom() {
    let h = harness().await;
    h.set_locked("mallory", true);
    follow(&h, "bob", "alice").await;     // accepted at once
    follow(&h, "alice", "mallory").await; // waits
    let ids = format!("id[]={}&id[]={}", h.account_id("bob"), h.account_id("mallory"));
    let (status, body, _) = h.api("GET", &format!("/api/v1/accounts/relationships?{ids}"), "alice", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let bob = &body[0];
    assert_eq!((bob["following"].clone(), bob["followed_by"].clone(), bob["requested"].clone()), (json!(false), json!(true), json!(false)));
    let mallory = &body[1];
    assert_eq!((mallory["following"].clone(), mallory["requested"].clone()), (json!(false), json!(true)));

    let (_, body, _) = h.api("GET", &format!("/api/v1/accounts/relationships?id[]={}", h.account_id("alice")), "mallory", None).await;
    assert_eq!(body[0]["requested_by"], true);
}
```

- [ ] **Step 2: Run it to see it fail**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test social_graph -- relationships > /tmp/t.log 2>&1; echo exit=$?`
Expected: FAIL. `followed_by` is false (the stub).

- [ ] **Step 3: Implement**

```rust
/// Mastodon's Relationship entity between `viewer` and `other`, read from the
/// viewer's own #social graph: their pod is the source of truth for what
/// they follow, who follows them, and what is waiting either way.
fn relationship(state: &AppState, viewer: &User, other_id: &str, other: Option<&User>) -> Value {
    let (following, followed_by, requested, requested_by) = match (other, state.stores.pod(viewer.id)) {
        (Some(other), Ok(pod)) => {
            let read = pod.read_store();
            let me = webid::actor(&viewer.username, &state.base_domain);
            let them = webid::actor(&other.username, &state.base_domain);
            let has = |role| follows::edge(&read, &me, role, &them).is_some();
            (has(Role::Following), has(Role::Follower), has(Role::Requested), has(Role::Pending))
        }
        _ => (false, false, false, false),
    };
    json!({
        "id": other_id,
        "following": following,
        "showing_reblogs": following,
        "notifying": false,
        "followed_by": followed_by,
        "blocking": false,
        "blocked_by": false,
        "muting": false,
        "muting_notifications": false,
        "requested": requested,
        "requested_by": requested_by,
        "domain_blocking": false,
        "endorsed": false,
        "note": "",
    })
}
```

`relationships` resolves each id (`translate::account_id_to_uuid`, then `db::find_by_id`, active only) and maps it through `relationship`. `resolve_request`'s hand-built JSON becomes `relationship(state, &user, id, Some(&requester))`. Import `brolly_activitypub::follows::{self, Role}`.

- [ ] **Step 4: Run the tests**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test social_graph --test mastodon_api --test mastodon_profile_flags > /tmp/t.log 2>&1; echo exit=$?`
Expected: `exit=0`. `mastodon_profile_flags`'s `approved.json()["followed_by"] == true` still holds.

- [ ] **Step 5: Pre-commit checks, then commit**

Run the pre-commit line and the full suite from House rules, then:

```bash
git add server/src/mastodon_api.rs server/tests/social_graph.rs
git commit -m "feat(mastodon): relationships read the social graph (BR3)

Relationships answered a stub, so every follow button showed the wrong
state. They now read the viewer's own #social graph.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git fetch && git rebase origin/main && git push origin HEAD:main
```

### Task 3.2: Follow and unfollow

**Files:**
- Modify: `server/src/mastodon_api.rs` (new `follow_account`, `unfollow_account`; routes)
- Test: `server/tests/social_graph.rs`

- [ ] **Step 1: Write the failing tests**

```rust
#[tokio::test]
async fn following_through_the_api_publishes_a_follow() {
    let h = harness().await;
    let (status, body, _) = h.api("POST", &format!("/api/v1/accounts/{}/follow", h.account_id("alice")), "bob", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["following"], true);
    assert!(has(&h, "alice", Role::Follower, "bob"));
}

#[tokio::test]
async fn following_a_locked_account_through_the_api_is_requested() {
    let h = harness().await;
    h.set_locked("alice", true);
    let (_, body, _) = h.api("POST", &format!("/api/v1/accounts/{}/follow", h.account_id("alice")), "bob", None).await;
    assert_eq!((body["following"].clone(), body["requested"].clone()), (json!(false), json!(true)));
}

#[tokio::test]
async fn following_twice_sends_one_follow() {
    let h = harness().await;
    let path = format!("/api/v1/accounts/{}/follow", h.account_id("alice"));
    h.api("POST", &path, "bob", None).await;
    h.api("POST", &path, "bob", None).await;
    let follows = brolly_activitypub::inbox::timeline(&h.pod("alice").read_store(), &inbox_of("alice"), &["Follow"], 10, None);
    assert_eq!(follows.len(), 1);
}

#[tokio::test]
async fn unfollowing_through_the_api_undoes_the_follow() {
    let h = harness().await;
    h.api("POST", &format!("/api/v1/accounts/{}/follow", h.account_id("alice")), "bob", None).await;
    let (status, body, _) = h.api("POST", &format!("/api/v1/accounts/{}/unfollow", h.account_id("alice")), "bob", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["following"], false);
    assert!(!has(&h, "alice", Role::Follower, "bob"));
}

#[tokio::test]
async fn you_cannot_follow_yourself() {
    let h = harness().await;
    let (status, _, _) = h.api("POST", &format!("/api/v1/accounts/{}/follow", h.account_id("bob")), "bob", None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}
```

- [ ] **Step 2: Run them to see them fail**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test social_graph -- through_the_api twice yourself legacy > /tmp/t.log 2>&1; echo exit=$?`
Expected: 404s from the catch-all.

- [ ] **Step 3: Implement**

```rust
/// `POST /api/v1/accounts/{id}/follow` — publish a Follow from the viewer's
/// outbox, through the one delivery path. Following someone you already
/// follow, or have asked to, sends nothing new.
pub async fn follow_account(State(state): State<AppState>, headers: HeaderMap, method: Method, uri: Uri, Path(id): Path<String>) -> Response {
    follow_or_unfollow(&state, &headers, &method, &uri, &id, true).await
}

/// `POST /api/v1/accounts/{id}/unfollow` — Undo the Follow behind the
/// viewer's edge (following or requested), named by the id the edge kept.
pub async fn unfollow_account(State(state): State<AppState>, headers: HeaderMap, method: Method, uri: Uri, Path(id): Path<String>) -> Response {
    follow_or_unfollow(&state, &headers, &method, &uri, &id, false).await
}

async fn follow_or_unfollow(state: &AppState, headers: &HeaderMap, method: &Method, uri: &Uri, id: &str, follow: bool) -> Response {
    if wrong_host(state, headers) {
        return not_found();
    }
    let Some((user, grant)) = authenticated(state, headers, method, uri).await else {
        return unauthorized();
    };
    if !oauth::has_scope(&grant.scopes, "write:follows") {
        return error(StatusCode::FORBIDDEN, "This action requires follow scope");
    }
    let Some(target) = translate::account_id_to_uuid(id) else { return not_found() };
    let Ok(Some(target)) = db::find_by_id(&state.pool, target).await else { return not_found() };
    if !target.is_active() {
        return not_found();
    }
    if target.id == user.id {
        return error(StatusCode::UNPROCESSABLE_ENTITY, "You can't follow yourself");
    }
    let Ok(pod) = state.stores.pod(user.id) else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "Pod unavailable");
    };
    let me = webid::actor(&user.username, &state.base_domain);
    let them = webid::actor(&target.username, &state.base_domain);
    let base = format!("https://{}.{}", user.username, state.base_domain);
    let (following, requested) = {
        let read = pod.read_store();
        (follows::edge(&read, &me, Role::Following, &them), follows::edge(&read, &me, Role::Requested, &them))
    };
    let activity = if follow {
        (following.is_none() && requested.is_none()).then(|| json!({"type": "Follow", "object": them}))
    } else {
        following.or(requested).and_then(|e| e.via).map(|via| json!({"type": "Undo", "object": via}))
    };
    if let Some(body) = activity {
        let activity = crate::outbox::as_activity_pub(&body, &me, &base);
        if crate::outbox::deliver(state, &user, &me, &activity).await.is_err() {
            return error(StatusCode::INTERNAL_SERVER_ERROR, "Delivery failed");
        }
    }
    Json(relationship(state, &user, id, Some(&target))).into_response()
}
```

**Legacy edges.** An edge from before BR5 has no `via`, and there's no Follow to Undo. Drop it on both sides directly. In `follow_or_unfollow`, before the `let activity = …` line:

```rust
    let legacy = !follow && following.as_ref().or(requested.as_ref()).is_some_and(|e| e.via.is_none());
    if legacy {
        let _ = pod.write(|w| {
            follows::drop(w, &me, Role::Following, &them)?;
            follows::drop(w, &me, Role::Requested, &them)
        });
        if let Ok(theirs) = state.stores.pod(target.id) {
            let _ = theirs.write(|w| {
                follows::drop(w, &them, Role::Follower, &me)?;
                follows::drop(w, &them, Role::Pending, &me)
            });
        }
        return Json(relationship(state, &user, id, Some(&target))).into_response();
    }
```

And the test, in Step 1:

```rust
#[tokio::test]
async fn unfollowing_a_legacy_follow_drops_both_sides() {
    // A follow recorded before BR5 has no Follow id to Undo.
    let h = harness().await;
    h.pod("bob").write(|w| follows::put(w, &actor("bob"), Role::Following, &actor("alice"), "2026-01-01T00:00:00.000000000Z", None)).unwrap();
    h.pod("alice").write(|w| follows::put(w, &actor("alice"), Role::Follower, &actor("bob"), "2026-01-01T00:00:00.000000000Z", None)).unwrap();
    let (status, body, _) = h.api("POST", &format!("/api/v1/accounts/{}/unfollow", h.account_id("alice")), "bob", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!has(&h, "bob", Role::Following, "alice"));
    assert!(!has(&h, "alice", Role::Follower, "bob"));
}
```

Routes: `.route("/api/v1/accounts/{id}/follow", post(follow_account))` and `.route("/api/v1/accounts/{id}/unfollow", post(unfollow_account))`, before the catch-all.

- [ ] **Step 4: Run the tests**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test social_graph --test mastodon_api > /tmp/t.log 2>&1; echo exit=$?`
Expected: `exit=0`.

- [ ] **Step 5: Pre-commit checks, the full suite, then commit**

Run the pre-commit line and the full suite from House rules, then:

```bash
git add server/src/mastodon_api.rs server/tests/social_graph.rs
git commit -m "feat(mastodon): follow and unfollow (BR3)

A Mastodon app, or a Solid app with a session, can follow and unfollow
through the API. Both go through the outbox's one delivery path; unfollow
Undoes the Follow its edge kept.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git fetch && git rebase origin/main && git push origin HEAD:main
```

### Task 3.3: Lookup, and the follower lists

**Files:**
- Modify: `server/src/mastodon_api.rs` (`lookup_account`, `account_followers`, `account_following`; routes)
- Test: `server/tests/social_graph.rs`

- [ ] **Step 1: Write the failing tests**

```rust
async fn get_public(h: &Harness, path: &str) -> (StatusCode, Value, axum::http::HeaderMap) {
    let response = h.router.clone().oneshot(Request::builder().method("GET").uri(path).header(header::HOST, BASE).body(Body::empty()).unwrap()).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null), headers)
}

#[tokio::test]
async fn lookup_finds_a_member_by_handle() {
    let h = harness().await;
    for acct in ["alice", &format!("alice@{BASE}")] {
        let (status, body, _) = get_public(&h, &format!("/api/v1/accounts/lookup?acct={acct}")).await;
        assert_eq!(status, StatusCode::OK, "{acct}");
        assert_eq!(body["id"], h.account_id("alice"));
    }
    let (status, _, _) = get_public(&h, "/api/v1/accounts/lookup?acct=alice@elsewhere.example").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "remote accounts wait for federation");
}

#[tokio::test]
async fn follower_lists_are_newest_first_and_paged() {
    let h = harness().await;
    follow(&h, "bob", "alice").await;
    follow(&h, "mallory", "alice").await;
    let (status, body, headers) = get_public(&h, &format!("/api/v1/accounts/{}/followers?limit=1", h.account_id("alice"))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body[0]["username"], "mallory");
    let next = headers[header::LINK].to_str().unwrap();
    assert!(next.contains("rel=\"next\""), "{next}");
    let path = next.split('<').nth(1).unwrap().split('>').next().unwrap();
    let path = path.trim_start_matches(&format!("https://{BASE}"));
    let (_, body, _) = get_public(&h, path).await;
    assert_eq!(body[0]["username"], "bob");

    let (_, body, _) = get_public(&h, &format!("/api/v1/accounts/{}/following", h.account_id("bob"))).await;
    assert_eq!(body[0]["username"], "alice");
}
```

Edge times come from `edge_now()` (Task 2.1), which is fixed-width to the nanosecond, so the two follows sort apart. Add to the lookup test:

```rust
    // `lookup` is a literal segment, so it wins over `{id}` and is never read
    // as an account id.
    let (status, body, _) = get_public(&h, "/api/v1/accounts/lookup?acct=bob").await;
    assert_eq!((status, body["username"].clone()), (StatusCode::OK, json!("bob")));
```

- [ ] **Step 2: Run them to see them fail**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test social_graph -- lookup lists > /tmp/t.log 2>&1; echo exit=$?`
Expected: 404s from the catch-all.

- [ ] **Step 3: Implement**

```rust
#[derive(Deserialize)]
pub struct LookupQuery { acct: String }

/// `GET /api/v1/accounts/lookup?acct=` — public, as Mastodon's is: the
/// handle is already public through WebFinger. Local members only until the
/// instance federates.
pub async fn lookup_account(State(state): State<AppState>, headers: HeaderMap, Query(q): Query<LookupQuery>) -> Response {
    if wrong_host(&state, &headers) {
        return not_found();
    }
    let acct = q.acct.trim_start_matches('@');
    let username = match acct.split_once('@') {
        Some((name, host)) if host == state.base_domain => name,
        Some(_) => return not_found(),
        None => acct,
    };
    let Ok(Some(user)) = db::find_by_username(&state.pool, username).await else { return not_found() };
    if !user.is_active() {
        return not_found();
    }
    Json(translate::account(&author_for(&state, &user).await, &state.base_domain)).into_response()
}

#[derive(Deserialize, Default)]
pub struct ListQuery { limit: Option<usize>, max_id: Option<usize> }

const LIST_DEFAULT: usize = 40;
const LIST_MAX: usize = 80;

/// `GET /api/v1/accounts/{id}/followers` and `/following` — public, as the
/// actor's collections are. Newest first; `max_id` is an opaque offset.
async fn follow_list(state: &AppState, headers: &HeaderMap, id: &str, q: ListQuery, role: Role, path: &str) -> Response {
    if wrong_host(state, headers) {
        return not_found();
    }
    let Some(uuid) = translate::account_id_to_uuid(id) else { return not_found() };
    let Ok(Some(user)) = db::find_by_id(&state.pool, uuid).await else { return not_found() };
    if !user.is_active() {
        return not_found();
    }
    let Ok(pod) = state.stores.pod(user.id) else { return error(StatusCode::INTERNAL_SERVER_ERROR, "Pod unavailable") };
    let me = webid::actor(&user.username, &state.base_domain);
    let all = follows::edges(&pod.read_store(), &me, role);
    let limit = q.limit.unwrap_or(LIST_DEFAULT).clamp(1, LIST_MAX);
    let start = q.max_id.unwrap_or(0).min(all.len());
    let mut accounts = Vec::new();
    for edge in all.iter().skip(start).take(limit) {
        if let Some(author) = local_author(state, &edge.actor).await {
            accounts.push(translate::account(&author, &state.base_domain));
        }
    }
    let mut response = Json(accounts).into_response();
    let next = start + limit;
    if next < all.len() {
        let link = format!("<https://{}{path}?limit={limit}&max_id={next}>; rel=\"next\"", state.base_domain);
        if let Ok(value) = axum::http::HeaderValue::from_str(&link) {
            response.headers_mut().insert(header::LINK, value);
        }
    }
    response
}

pub async fn account_followers(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<String>, Query(q): Query<ListQuery>) -> Response {
    let path = format!("/api/v1/accounts/{id}/followers");
    follow_list(&state, &headers, &id, q, Role::Follower, &path).await
}

pub async fn account_following(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<String>, Query(q): Query<ListQuery>) -> Response {
    let path = format!("/api/v1/accounts/{id}/following");
    follow_list(&state, &headers, &id, q, Role::Following, &path).await
}
```

Routes: `/api/v1/accounts/lookup` (GET), `/api/v1/accounts/{id}/followers` and `/following` (GET). `link` is already in the CORS layer's `EXPOSE_HEADERS`, so a browser can read the next-page header.

- [ ] **Step 4: Run the tests**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test social_graph --test mastodon_api > /tmp/t.log 2>&1; echo exit=$?`
Expected: `exit=0`.

- [ ] **Step 5: Pre-commit checks, the full suite, then commit**

Run the pre-commit line and the full suite from House rules, then:

```bash
git add server/src/mastodon_api.rs server/tests/social_graph.rs
git commit -m "feat(mastodon): account lookup and follower lists (BR3)

Handles resolve to accounts, and follower and following lists answer
newest first and paged, as Mastodon's do.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git fetch && git rebase origin/main && git push origin HEAD:main
```

### Task 3.4: Follow notifications

**Files:**
- Modify: `server/src/mastodon_api.rs` (`notifications`; route)
- Test: `server/tests/social_graph.rs`

- [ ] **Step 1: Write the failing tests**

```rust
#[tokio::test]
async fn follows_and_requests_are_notifications() {
    let h = harness().await;
    follow(&h, "bob", "alice").await;
    h.set_locked("alice", true);
    follow(&h, "mallory", "alice").await;
    let (status, body, _) = h.api("GET", "/api/v1/notifications", "alice", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let kinds: Vec<(String, String)> = body.as_array().unwrap().iter()
        .map(|n| (n["type"].as_str().unwrap().to_string(), n["account"]["username"].as_str().unwrap().to_string()))
        .collect();
    assert_eq!(kinds, vec![("follow_request".into(), "mallory".into()), ("follow".into(), "bob".into())]);

    let (_, only, _) = h.api("GET", "/api/v1/notifications?types[]=follow_request", "alice", None).await;
    assert_eq!(only.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn notifications_need_a_session() {
    let h = harness().await;
    let (status, _, _) = get_public(&h, "/api/v1/notifications").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}
```

- [ ] **Step 2: Run them to see them fail**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test social_graph -- notifications > /tmp/t.log 2>&1; echo exit=$?`
Expected: both fail with 404 from the catch-all, and both pass once the route exists.

- [ ] **Step 3: Implement**

```rust
/// `GET /api/v1/notifications` — the follow kinds only: `follow` from the
/// follower edges, `follow_request` from the pending ones, newest first.
/// Mentions, favourites and the rest are not built yet; answering the kinds
/// we have is honest, and is what lets a Mastodon app approve a request.
pub async fn notifications(State(state): State<AppState>, headers: HeaderMap, method: Method, uri: Uri, axum::extract::RawQuery(query): axum::extract::RawQuery) -> Response {
    if wrong_host(&state, &headers) {
        return not_found();
    }
    let Some((user, _)) = authenticated(&state, &headers, &method, &uri).await else { return unauthorized() };
    let Ok(pod) = state.stores.pod(user.id) else { return error(StatusCode::INTERNAL_SERVER_ERROR, "Pod unavailable") };
    let types = repeated(query.as_deref(), "types");
    let excluded = repeated(query.as_deref(), "exclude_types");
    let wanted = |kind: &str| (types.is_empty() || types.iter().any(|t| t == kind)) && !excluded.iter().any(|t| t == kind);
    let me = webid::actor(&user.username, &state.base_domain);
    let mut found: Vec<(String, &str, follows::Edge)> = Vec::new();
    {
        let read = pod.read_store();
        for (kind, role) in [("follow", Role::Follower), ("follow_request", Role::Pending)] {
            if wanted(kind) {
                for edge in follows::edges(&read, &me, role) {
                    found.push((edge.since.clone().unwrap_or_default(), kind, edge));
                }
            }
        }
    }
    found.sort_by(|a, b| b.0.cmp(&a.0));
    let mut out = Vec::new();
    for (since, kind, edge) in found.into_iter().take(page_limit(None)) {
        if let Some(author) = local_author(&state, &edge.actor).await {
            let account = translate::account(&author, &state.base_domain);
            out.push(json!({
                "id": format!("{since}|{kind}|{}", account["id"].as_str().unwrap_or_default()),
                "type": kind,
                "created_at": since,
                "account": account,
            }));
        }
    }
    Json(out).into_response()
}
```

`repeated` is the helper `relationships` already uses. Check it accepts both `types` and `types[]`; extend it if it doesn't. Route: `.route("/api/v1/notifications", get(notifications))`.

- [ ] **Step 4: Run the tests**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test social_graph --test mastodon_api > /tmp/t.log 2>&1; echo exit=$?`
Expected: `exit=0`.

- [ ] **Step 5: Pre-commit checks, the full suite, then commit**

Run the pre-commit line and the full suite from House rules, then:

```bash
git add server/src/mastodon_api.rs server/tests/social_graph.rs
git commit -m "feat(mastodon): follow and follow-request notifications (BR3)

Mastodon apps show follow requests through notifications, so approving
one there needs them. Only the follow kinds are answered; the rest wait
for their own work.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git fetch && git rebase origin/main && git push origin HEAD:main
```

---

## Chunk 4: WebID ↔ actor (BR4), and the checks (BR6)

### Task 4.1: The actor names its WebID

**Files:**
- Modify: `adapters/activitypub/src/actor.rs` (`context`, `person`)
- Test: `adapters/activitypub/src/actor.rs`'s `mod tests`, and `server/tests/activitypub_discovery.rs`

- [ ] **Step 1: Write the failing test** in `actor.rs`'s tests:

```rust
    #[test]
    fn a_person_names_its_webid() {
        let doc = person("alice", "brolly.test", "PEM", "", "", None, Flags::default());
        assert_eq!(doc["webid"], "https://alice.brolly.test/profile#me");
        let context = doc["@context"].to_string();
        assert!(context.contains("http://www.w3.org/ns/solid/terms#webid"), "{context}");
    }
```

If `Flags` has no `Default`, build it the way the existing tests in that module do.

- [ ] **Step 2: Run it to see it fail**

Run: `cargo test -p brolly-activitypub -- actor > /tmp/t.log 2>&1; echo exit=$?`
Expected: FAIL, `doc["webid"]` is null.

- [ ] **Step 3: Implement.** In `context()`, add to the object: `"webid": {"@id": "http://www.w3.org/ns/solid/terms#webid", "@type": "@id"}`. In `person`, add `"webid": webid::webid(username, base_domain),` beside `"url"`, with a comment saying it is the actor half of BR4's two-way link, and that WebFinger already uses the same relation.

- [ ] **Step 4: Run the tests**

Run: `cargo test -p brolly-activitypub > /tmp/t.log 2>&1; echo exit=$?; DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test activitypub_discovery > /tmp/t2.log 2>&1; echo exit=$?`
Expected: both `exit=0`.

- [ ] **Step 5: Pre-commit checks, then commit**

Run the pre-commit line and the full suite from House rules, then:

```bash
git add adapters/activitypub/src/actor.rs
git commit -m "feat(activitypub): the actor names its WebID (BR4)

The actor half of the two-way link: solid:webid, the relation WebFinger
already publishes. Apps that find the actor can find the person, and
check the link from the profile's side.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git fetch && git rebase origin/main && git push origin HEAD:main
```

### Task 4.2: The profile names its actor

**Files:**
- Modify: `domain/src/vocab.rs` (`FOAF_ACCOUNT`)
- Modify: `adapters/solid/src/profile.rs` (`document`, `reserved`, `at_reserved_position`)
- Modify: `server/src/profile.rs` (`Identity` gains `actor`; the one `graph::document` call)
- Test: `server/tests/pod_http.rs`, beside `a_self_asserted_storage_root_is_dropped_and_the_deployments_is_served` (~line 1780). `adapters/solid/src/profile.rs` has no unit tests; the reserved positions are tested over HTTP.

- [ ] **Step 1: Write the failing tests** in `server/tests/pod_http.rs`, using its `harness`, `send`, `holds`, `t`, `get_accepting`, `PROFILE`, `ME` and `FOAF`:

```rust
const ACTOR: &str = "https://alice.brolly.test/actor";

/// BR4: the profile names the member's actor, the WebID half of the two-way
/// link (the actor names the WebID). A deployment fact, served whatever the
/// member stored.
#[tokio::test]
async fn the_profile_names_its_actor() {
    let h = harness().await;
    let (_, body, _) = get_accepting(&h, "/profile", "text/turtle").await;
    assert!(body.contains(&format!("{FOAF}account")), "got: {body}");
    assert!(body.contains(ACTOR), "got: {body}");
}

/// A member can't point their profile at someone else's actor: the slot is
/// reserved, as `space:storage` is.
#[tokio::test]
async fn a_self_asserted_account_link_is_dropped_and_the_deployments_is_served() {
    let h = harness().await;
    let (status, text, _) = h
        .send(
            "PUT",
            "/profile",
            Some(("text/turtle", "<#me> <http://xmlns.com/foaf/0.1/account> <https://evil.example/actor> .")),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{text}");
    let pod = h.stores.pod(h.user).unwrap();
    assert!(!holds(&pod, &t(PROFILE, ME, &format!("{FOAF}account"), "https://evil.example/actor")));
    let (_, body, _) = get_accepting(&h, "/profile", "text/turtle").await;
    assert!(!body.contains("evil.example"), "got: {body}");
    assert_eq!(body.matches(&format!("{FOAF}account")).count(), 1, "one account link, the deployment's: {body}");
}
```

If the Turtle serialiser abbreviates with a `foaf:` prefix, the `contains(&format!("{FOAF}account"))` checks miss. In that case, ask for `application/n-triples` (as other tests in the file do, if any) or match on `foaf:account` as well.

- [ ] **Step 2: Run them to see them fail**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test pod_http -- account > /tmp/t.log 2>&1; echo exit=$?`
Expected: `the_profile_names_its_actor` fails, and the second fails on the PUT's stored triple.

- [ ] **Step 3: Implement.**
  - `vocab.rs`: `pub const FOAF_ACCOUNT: &str = "http://xmlns.com/foaf/0.1/account";`
  - `profile.rs`: `document(store, webid, document, storage_root, issuer, actor)` and `reserved(…, actor)` push `Quad::new(me, iri(vocab::FOAF_ACCOUNT), object(actor), graph)`. `at_reserved_position` adds `|| slot(&me, vocab::FOAF_ACCOUNT)`.
  - Update the doc comments: "the derived five" becomes six, and "eight positions" becomes nine. Say that the account link is the profile half of BR4's two-way link.
  - `server/src/profile.rs`: `Identity` gains `actor: webid::actor(username, base_domain)` and passes `&id.actor` to `graph::document`.

- [ ] **Step 4: Run the tests**

Run: `cargo test -p brolly-solid > /tmp/t.log 2>&1; echo exit=$?; DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test pod_http --test solid_oidc_flow > /tmp/t2.log 2>&1; echo exit=$?`
Expected: both `exit=0`.

- [ ] **Step 5: Pre-commit checks, the full suite, then commit**

Run the pre-commit line and the full suite from House rules, then:

```bash
git add domain/src/vocab.rs adapters/solid/src/profile.rs server/src/profile.rs server/tests/pod_http.rs
git commit -m "feat(solid): the profile names its actor (BR4)

The profile half of the two-way link: foaf:account, a ninth reserved
position, so a member can't point it at someone else's actor.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git fetch && git rebase origin/main && git push origin HEAD:main
```

### Task 4.3: Export and CORS, pinned (BR6)

**Files:**
- Test: `server/tests/social_graph.rs`

- [ ] **Step 1: Write the tests**

```rust
// --- BR6 ----------------------------------------------------------------------

#[tokio::test]
async fn the_export_carries_the_social_graph() {
    let h = harness().await;
    follow(&h, "bob", "alice").await;
    let cookie = h.login("alice").await;
    let response = h.router.clone().oneshot(
        Request::builder().method("GET").uri("/account/export").header(header::HOST, BASE).header(header::COOKIE, cookie).body(Body::empty()).unwrap(),
    ).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = String::from_utf8(response.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    assert!(body.contains(&format!("<{}#social>", actor("alice"))), "the #social graph is missing");
    assert!(body.contains("https://brolly.id/ns#followerSince"), "follow times are missing");
}

#[tokio::test]
async fn a_browser_app_may_call_the_social_api() {
    let h = harness().await;
    let response = h.router.clone().oneshot(
        Request::builder().method("OPTIONS").uri("/api/v1/accounts/relationships")
            .header(header::HOST, BASE)
            .header(header::ORIGIN, "https://tasks.example")
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
            .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "authorization, dpop")
            .body(Body::empty()).unwrap(),
    ).await.unwrap();
    let headers = response.headers();
    assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], "https://tasks.example");
    let allowed = headers[header::ACCESS_CONTROL_ALLOW_HEADERS].to_str().unwrap().to_ascii_lowercase();
    assert!(allowed.contains("dpop") && allowed.contains("authorization"), "{allowed}");
}
```

Check the export route's path in `lib.rs` (`/account/export`) and the host it answers on (apex or member subdomain); copy what `dashboard.rs`'s export test sends. The export serialises N-Quads, so a graph prints as `<…#social>`.

- [ ] **Step 2: Run them.** They should pass at once. If one fails, that is a real gap: fix it in the smallest way and note it in the commit.
- [ ] **Step 3: Pre-commit checks, then commit**

Run the pre-commit line and the full suite from House rules, then:

```bash
git add server/tests/social_graph.rs
git commit -m "test(social): the export carries follows; browser apps may call the social API (BR6)

Both already held; these pin them, since the Tasks app relies on both.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git fetch && git rebase origin/main && git push origin HEAD:main
```

---

## Chunk 5: Record the decision

### Task 5.1: ADR 0025, a Solid session is a social credential

**Files:**
- Create: `docs/architecture/adr/0025-a-solid-session-is-a-social-credential.md`
- Modify: `docs/architecture/adr/README.md` (the index)

- [ ] **Step 1: Write the ADR** in the house format; copy the headings of ADR 0024. Cover:

  - **Context:** the Tasks app connects people through fediverse follows, and nk decided on one sign-in.
  - **Decision:** a verified local Solid-OIDC session acts as its member on the Mastodon Client API and the outbox, with `read write follow push`.
  - **Consequences:**
    - any Solid app a member signs in to can post, follow and approve as them;
    - linked and foreign WebIDs are refused, because the social surface acts as an account;
    - Mastodon bearer tokens are unchanged;
    - narrowing this later means scopes on Solid tokens, which Solid-OIDC doesn't define today.
  - **The follow lifecycle (BR2):** Follow, then Accept or Reject. Each side keeps its own dated edge with the Follow's id. Answers and Undos reach only their target.
  - **BR4's terms:** `solid:webid` on the actor and `foaf:account` on the profile, and why: they are terms Solid and fediverse readers already know, and `alsoKnownAs` means migration to Mastodon.

- [ ] **Step 2: Add it to the index and run** `./tools/check-doc-paths.sh`.
- [ ] **Step 3: Commit**

Run the pre-commit line and the full suite from House rules, then:

```bash
git add docs/architecture/adr/0025-a-solid-session-is-a-social-credential.md docs/architecture/adr/README.md
git commit -m "docs: ADR 0025 — a Solid session is a social credential

Records the one-sign-in decision behind BR1, the follow lifecycle, and
the WebID/actor terms, with what each costs.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git fetch && git rebase origin/main && git push origin HEAD:main
```

---

## Done when

- `server/tests/social_graph.rs` passes, along with the whole suite (`--no-fail-fast`, flakes aside).
- With a Solid session alone, Bob can look up `alice`, follow her, see the relationship, and unfollow.
- Alice, locked, sees Bob's request in `/api/v1/follow_requests` and in `/api/v1/notifications`, and approves it. Each pod's `#social` graph says so, with times.
- `/followers` and `/following` list only accepted follows.
- Alice's actor names her WebID, and her profile names her actor.
- The Tasks app's People work (its delivery step 2) can start against this.
