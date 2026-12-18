//! Solid writes to records (stage 4c-b, H6, H7): PUT, PATCH and DELETE at
//! a record position under `/~/at/`, and POST to a collection, through the
//! one sequence (`record_write::solid`) when `AppState::one_write_path` is
//! on. Off, the pod routes never call here and the guard's 409 stands.
//!
//! Before the sequence, in this order: the member is active and the
//! credential resolves (`pod::resolve`); WAC (Write on the record for PUT,
//! PATCH and DELETE, whether or not it exists; Append or Write on the
//! collection for POST; the owner always, ADR 0019); the body, bounded by
//! the record limit; the quota (never for DELETE); and the body's
//! admission (H5). A stranger is refused here, so their attempt leaves no
//! commit, no event and no dirty row.
//!
//! The WAC check is not repeated under the member lock: a grant revoked
//! between it and the commit can let one write through, as for any LDP
//! write today (4c-b, R11).

use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use brolly_atproto::record_body::{self, BodyRefusal};
use brolly_authz::AccessMode;
use brolly_solid::conditional;
use brolly_solid::ldp::{self, LdpError};
use brolly_solid::patch;
use brolly_store::reserved::Class;

use crate::AppState;
use crate::record_write::{self, Author, SolidBody, SolidMethod, SolidOp};

/// Where a Solid write lands in the namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    /// `/~/at/{collection}/{rkey}`: PUT, PATCH or DELETE.
    Record { collection: String, rkey: String },
    /// `/~/at/{collection}/`: POST.
    Collection { collection: String },
}

/// The body as the route has it.
pub(crate) enum Incoming {
    /// PUT and POST: not yet read, so it is bounded by the record limit.
    Raw(axum::extract::Request),
    /// PATCH: the route's extractor has it.
    Buffered(axum::body::Bytes),
    /// DELETE.
    Empty,
}

/// The guard's own classification, from the path alone (`layout::classify`
/// is syntactic): a `Reserved` place for PUT, PATCH and DELETE, a
/// `Collection` for POST. Anything else stays ordinary LDP, POST `/~/at/`
/// included.
pub(crate) fn target(method: &Method, path: &str) -> Option<Target> {
    let class = brolly_atproto::layout::classify("/~/", path);
    let rest = path.strip_prefix("/~/at/")?;
    match (class, method) {
        (Class::Reserved, m) if *m == Method::PUT || *m == Method::PATCH || *m == Method::DELETE => {
            let (collection, rkey) = rest.split_once('/')?;
            Some(Target::Record {
                collection: collection.to_string(),
                rkey: rkey.to_string(),
            })
        }
        (Class::Collection, m) if *m == Method::POST => Some(Target::Collection {
            collection: rest.strip_suffix('/')?.to_string(),
        }),
        _ => None,
    }
}

/// How large a record's body may be: the record block's limit (R2), or the
/// pod routes' upload limit if that is lower.
fn body_limit(state: &AppState) -> usize {
    brolly_atproto::repo::MAX_RECORD_BYTES.min(state.max_upload_bytes)
}

/// The profile collection, whose one record is the member's own while one
/// profile is on (4c-b, R5).
const PROFILE: &str = "app.bsky.actor.profile";

/// One Solid write to a record, answered as LDP answers.
pub(crate) async fn write(
    state: &AppState,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    path: &str,
    target: Target,
    incoming: Incoming,
) -> Response {
    let request = match crate::pod::resolve(state, headers, method, uri, path).await {
        Ok(r) => r,
        Err(response) => return response,
    };
    let (solid_method, collection, rkey, wac_path, mode) = match &target {
        Target::Record { collection, rkey } => (
            if *method == Method::PUT {
                SolidMethod::Put
            } else if *method == Method::PATCH {
                SolidMethod::Patch
            } else {
                SolidMethod::Delete
            },
            collection.clone(),
            Some(rkey.clone()),
            path.to_string(),
            AccessMode::Write,
        ),
        Target::Collection { collection } => (
            SolidMethod::Post,
            collection.clone(),
            None,
            path.to_string(),
            AccessMode::Append,
        ),
    };
    // 1. WAC (H7): Write on the record, whether or not it exists; Append or
    //    Write on the collection for POST. 401 or 403 as LDP answers.
    match ldp::may(
        &request.pod.read_store(),
        &request.base,
        &wac_path,
        &request.subject,
        mode,
    ) {
        Ok(true) => {}
        Ok(false) => {
            return crate::pod::ldp_error(LdpError::Denied, request.authenticated, &request.apex);
        }
        Err(e) => return crate::pod::ldp_error(e, request.authenticated, &request.apex),
    }
    let agent = if request.subject.owns(&request.base) {
        Author::Owner
    } else {
        Author::Grantee
    };
    // R5: while one profile is on, the profile record is projected from
    // the WebID; a grantee's write there would be overwritten silently.
    if agent == Author::Grantee && state.profile_sync && collection == PROFILE {
        return (StatusCode::FORBIDDEN, "the profile is the member's").into_response();
    }
    // 2. The body, bounded (R2): over the limit is the pod routes' 413.
    let body = match incoming {
        Incoming::Raw(raw) => match axum::body::to_bytes(raw.into_body(), body_limit(state)).await
        {
            Ok(body) => body,
            Err(_) => return crate::pod::over_limit(),
        },
        Incoming::Buffered(body) => {
            if body.len() > body_limit(state) {
                return crate::pod::over_limit();
            }
            body
        }
        Incoming::Empty => axum::body::Bytes::new(),
    };
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .map(str::to_owned);
    // 3. The quota, never for a DELETE (R1): a full pod must shrink.
    if solid_method != SolidMethod::Delete
        && !crate::pod::within_quota(state, &request.user, body.len()).await
    {
        return crate::pod::quota_exceeded();
    }
    let resource = match &rkey {
        Some(rkey) => brolly_atproto::ingest::resource_iri(&request.storage_root, &collection, rkey),
        None => brolly_atproto::layout::collection_container(&request.storage_root, &collection),
    };
    // 4. The body's admission (H5), and the op.
    let body = match solid_method {
        SolidMethod::Delete => SolidBody::None,
        _ if content_type.is_none() => {
            return (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "a record's body needs a Content-Type: application/json or an RDF syntax",
            )
                .into_response();
        }
        SolidMethod::Put => {
            let ct = content_type.as_deref().unwrap_or_default();
            match record_body::admit_bytes(ct, &body, &resource, &collection) {
                Ok(value) => SolidBody::Value(value),
                Err(refused) => return body_refused(&refused),
            }
        }
        SolidMethod::Post => {
            // H6: collections hold no containers.
            if crate::pod::link_requests_container(headers) {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "a collection under /~/at/ holds records, not containers",
                )
                    .into_response();
            }
            let ct = content_type.clone().unwrap_or_default();
            if let Err(refused) = record_body::accepts(&ct) {
                return body_refused(&refused);
            }
            SolidBody::Bytes {
                content_type: ct,
                bytes: body,
            }
        }
        SolidMethod::Patch => {
            let ct = content_type.as_deref().unwrap_or_default();
            let parsed = match crate::pod::patch_body(ct, &body) {
                Ok(parsed) => parsed,
                Err(response) => return response,
            };
            match patch::prepare(parsed, &resource) {
                Ok(prepared) => SolidBody::Patch(prepared),
                Err(e) => {
                    return crate::pod::patch_error(e, request.authenticated, &request.apex);
                }
            }
        }
    };
    let slug = headers
        .get("slug")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let op = SolidOp {
        method: solid_method,
        collection: collection.clone(),
        rkey,
        slug,
        body,
        preconditions: crate::pod::preconditions(headers),
        agent,
    };
    // 5. The sequence.
    match record_write::solid(state, &request.user, op).await {
        Ok(written) => answer(&request, &collection, &written),
        Err(response) => response,
    }
}

/// H5's refusals: 415 for a media type, 422 for a body.
fn body_refused(refused: &BodyRefusal) -> Response {
    let status = if refused.is_unsupported_type() {
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    } else {
        StatusCode::UNPROCESSABLE_ENTITY
    };
    (status, refused.to_string()).into_response()
}

/// LDP's answer to a landed write: 201 with `Location` and H6's `Link` set
/// when it made the record, 204 otherwise, with the record's new `ETag`.
fn answer(
    request: &crate::pod::PodRequest,
    collection: &str,
    written: &record_write::SolidWritten,
) -> Response {
    let resource =
        brolly_atproto::ingest::resource_iri(&request.storage_root, collection, &written.rkey);
    if !written.committed {
        tracing::info!(%resource, "a Solid delete removed a leftover the repo never held; no commit");
    }
    let mut response = if written.created {
        let mut response =
            (StatusCode::CREATED, [(header::LOCATION, resource.clone())]).into_response();
        if let Ok(value) = axum::http::HeaderValue::from_str(&crate::pod::links(
            &request.base,
            &resource,
            &request.storage_root,
            &request.webid,
            Some(brolly_store::resources::Kind::RdfSource),
        )) {
            response.headers_mut().insert(header::LINK, value);
        }
        response
    } else {
        StatusCode::NO_CONTENT.into_response()
    };
    if let Some(version) = &written.etag {
        let tag = conditional::etag(
            version,
            conditional::token(brolly_domain::syntax::WriteFormat::Turtle),
        );
        if let Ok(value) = axum::http::HeaderValue::from_str(&tag) {
            response.headers_mut().insert(header::ETAG, value);
        }
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_record_positions_and_collection_posts_are_targets() {
        let record = Target::Record {
            collection: "app.bsky.feed.post".into(),
            rkey: "3kaaaaaaaaaaa".into(),
        };
        for m in [Method::PUT, Method::PATCH, Method::DELETE] {
            assert_eq!(
                target(&m, "/~/at/app.bsky.feed.post/3kaaaaaaaaaaa"),
                Some(record.clone())
            );
        }
        assert_eq!(target(&Method::POST, "/~/at/app.bsky.feed.post/3kaaaaaaaaaaa"), None);
        assert_eq!(
            target(&Method::POST, "/~/at/app.bsky.feed.post/"),
            Some(Target::Collection {
                collection: "app.bsky.feed.post".into()
            })
        );
        for (m, path) in [
            (Method::PUT, "/~/at/app.bsky.feed.post/"),
            (Method::POST, "/~/at/"),
            (Method::PUT, "/~/at/app.bsky.feed.post/x.acl"),
            (Method::PUT, "/~/at/app.bsky.feed.post/a/b"),
            (Method::PUT, "/~/www.example.com/index.html"),
            (Method::PUT, "/~/moderation/held/at/app.bsky.feed.post/x"),
        ] {
            assert_eq!(target(&m, path), None, "{m} {path}");
        }
    }
}
