//! The AppView proxy (stage 3, D): `app.bsky.*` methods this server does not
//! implement, forwarded to a configured AppView on the member's behalf.
//!
//! A PDS is not an AppView: timelines, threads, profiles-with-counts and
//! search are the network's aggregate view, and the reference world answers
//! them at a separate service the PDS delegates to. This is that delegation:
//!
//! * **What forwards** is an unmounted method in the AppView's namespace,
//!   `app.bsky.*`, and nothing else. `com.atproto.*` is ours or nobody's — a
//!   PDS that forwarded its own namespace would split its identity — and other
//!   namespaces are not the AppView's to answer.
//! * **Protected methods never forward**: account state the PDS owns. Both are
//!   mounted locally today; the list is the guard that keeps them from ever
//!   leaking upstream if a route were lost.
//! * **Credentials never forward.** The client's `Authorization` and `DPoP`
//!   are credentials for *this* server; replayed at the AppView they would be
//!   a token leaked to a third party. In their place goes a service-auth token
//!   the member's key signs, `aud` the AppView, `lxm` the method — the
//!   AppView's own delegation model. Anonymous callers forward anonymously:
//!   AppView reads are public.
//! * **The answer is the AppView's.** Status, type and body stream back as
//!   they came; a proxy that rewrote them would be lying about whose answer it
//!   is. An AppView that cannot be reached is the reference's
//!   `UpstreamFailure`, a 502 — "configured but down" is not "not
//!   implemented", and the difference is whether a client retries.
//!
//! **`atproto-proxy` reaches any service** (D's 2026-12-09 amendment, the
//! live check: bsky.app's DMs go to `did:web:api.bsky.chat#bsky_chat` through
//! the PDS). A client naming `{did}#{id}` is forwarded to the service `#{id}`
//! in that DID's document, found through the same hardened client, cached for
//! ten minutes — the reference PDS's `parseProxyHeader`. Such a target is not
//! one the operator chose, so it takes authenticated callers only; the
//! account-management methods in [`PROTECTED`] never leave, whoever is named;
//! and `chat.bsky.*` needs a full session or a privileged app password
//! ([`is_privileged`]). With no header, only `app.bsky.*` has a default: the
//! configured AppView.
//!
//! Configuration-gated and off by default (`BROLLY_APPVIEW_URL` and
//! `BROLLY_APPVIEW_DID`, both or neither): unset, every unimplemented method
//! answers 501 exactly as before.

use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::json;
use url::Url;

/// Methods that never forward, whoever a client names: the preferences this
/// server answers from its own storage (stage 3, C), and the reference PDS's
/// `PROTECTED_METHODS` — account management, which "must be used directly,
/// not proxied or service-authed".
pub const PROTECTED: &[&str] = &[
    "app.bsky.actor.getPreferences",
    "app.bsky.actor.putPreferences",
    "com.atproto.admin.sendEmail",
    "com.atproto.identity.requestPlcOperationSignature",
    "com.atproto.identity.signPlcOperation",
    "com.atproto.identity.updateHandle",
    "com.atproto.server.activateAccount",
    "com.atproto.server.confirmEmail",
    "com.atproto.server.createAppPassword",
    "com.atproto.server.deactivateAccount",
    "com.atproto.server.getAccountInviteCodes",
    "com.atproto.server.getSession",
    "com.atproto.server.listAppPasswords",
    "com.atproto.server.requestAccountDelete",
    "com.atproto.server.requestEmailConfirmation",
    "com.atproto.server.requestEmailUpdate",
    "com.atproto.server.revokeAppPassword",
    "com.atproto.server.updateEmail",
];

/// A feed page can be large and an AppView slow under load; this bounds the
/// whole exchange, not the first byte.
const TIMEOUT: Duration = Duration::from_secs(30);

/// A DID document is small; a resolver that waited 30 s or read megabytes
/// for one would be a resolver an attacker could park.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_DID_DOCUMENT: usize = 64 * 1024;

/// How long a resolved service endpoint is trusted, and how many are kept.
const ENDPOINT_TTL: Duration = Duration::from_secs(600);
const ENDPOINT_CACHE: u64 = 1000;

/// The PLC directory a `did:plc` resolves through.
const PLC_DIRECTORY: &str = "https://plc.directory";

/// Request headers a client sends that the AppView reads. Everything else —
/// credentials, cookies, hop-by-hop headers, the client's own `atproto-proxy`
/// — stays here.
const FORWARDED_REQUEST: &[&str] = &[
    "accept",
    "accept-language",
    "content-type",
    "content-encoding",
    "atproto-accept-labelers",
    "x-bsky-topics",
];

/// Response headers the AppView sets that the client reads. A `set-cookie`
/// from a third party has no business on our origin.
const FORWARDED_RESPONSE: &[&str] = &[
    "content-type",
    "content-language",
    "content-encoding",
    "atproto-content-labelers",
    "atproto-repo-rev",
    "retry-after",
];

/// Is this method one that never forwards? Compared case-insensitively, as
/// the reference normalises method names.
pub fn is_protected(nsid: &str) -> bool {
    PROTECTED.iter().any(|p| p.eq_ignore_ascii_case(nsid))
}

/// Does this method forward with no `atproto-proxy`, to the configured
/// AppView? Only the AppView's own namespace has a default service.
pub fn forwardable(nsid: &str) -> bool {
    nsid.starts_with("app.bsky.") && !is_protected(nsid)
}

/// Does this method need a full session or a privileged app password? The
/// reference's `isPrivilegedMethod`: direct messages.
pub fn is_privileged(nsid: &str) -> bool {
    nsid.to_ascii_lowercase().starts_with("chat.bsky.")
}

/// A parsed `atproto-proxy`: `{did}#{service}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyTo {
    pub did: String,
    pub service: String,
}

/// Parse an `atproto-proxy` value by the reference's rules: exactly one `#`,
/// a non-empty DID before it and a non-empty service id after it, no spaces.
pub fn parse_proxy_header(value: &str) -> Option<ProxyTo> {
    if value.contains(' ') {
        return None;
    }
    let (did, service) = value.split_once('#')?;
    if did.is_empty() || service.is_empty() || service.contains('#') {
        return None;
    }
    Some(ProxyTo {
        did: did.to_owned(),
        service: service.to_owned(),
    })
}

/// Where a forwarded call goes.
#[derive(Debug, Clone)]
pub enum Route {
    /// The operator's AppView, at its configured origin.
    Configured,
    /// A service found in a DID document: its DID (the service token's
    /// `aud`) and its origin.
    Resolved { did: String, origin: Url },
}

/// A target that could not be resolved to an origin. The reason is logged;
/// the caller hears the reference's one sentence.
#[derive(Debug)]
pub struct Unresolved;

/// The configured AppView: where it is, who it is, and the hardened client
/// that reaches it.
pub struct AppView {
    origin: Url,
    did: String,
    http: reqwest::Client,
    /// The resolver's transport: the same hardening, a shorter timeout.
    resolve_http: reqwest::Client,
    plc: Url,
    /// Tests only: loopback and plain HTTP endpoints are allowed.
    local: bool,
    /// `{did}#{service}` → origin, positive answers only.
    endpoints: moka::future::Cache<String, Url>,
}

impl AppView {
    /// Production: an `https` origin with no path, on public addresses only.
    pub fn new(origin: &str, did: &str) -> Result<Self, String> {
        Self::build(origin, did, false)
    }

    /// For tests that stand an AppView up on `http://127.0.0.1:PORT`. The one
    /// place loopback and plain HTTP are allowed, and only by a caller that
    /// asks — a deployment configures `new`.
    pub fn for_tests(origin: &str, did: &str) -> Result<Self, String> {
        Self::build(origin, did, true)
    }

    fn build(origin: &str, did: &str, local: bool) -> Result<Self, String> {
        let origin = Url::parse(origin).map_err(|e| format!("BROLLY_APPVIEW_URL: {e}"))?;
        if !(origin.scheme() == "https" || local && origin.scheme() == "http") {
            return Err("BROLLY_APPVIEW_URL must be https".into());
        }
        if origin.path() != "/" || origin.query().is_some() || origin.fragment().is_some() {
            return Err("BROLLY_APPVIEW_URL must be an origin, with no path".into());
        }
        let well_formed = (did.starts_with("did:plc:") || did.starts_with("did:web:"))
            && !did.contains('#')
            && did.len() > 8;
        if !well_formed {
            return Err("BROLLY_APPVIEW_DID must be a did:plc or did:web, with no fragment".into());
        }
        let http = crate::client_metadata::hardened_http(local, local, TIMEOUT)
            .map_err(|e| format!("building the AppView client: {e}"))?;
        let resolve_http = crate::client_metadata::hardened_http(local, local, RESOLVE_TIMEOUT)
            .map_err(|e| format!("building the DID resolver's client: {e}"))?;
        let plc = Url::parse(PLC_DIRECTORY).map_err(|e| format!("the PLC directory: {e}"))?;
        Ok(Self {
            origin,
            did: did.to_owned(),
            http,
            resolve_http,
            plc,
            local,
            endpoints: moka::future::Cache::builder()
                .max_capacity(ENDPOINT_CACHE)
                .time_to_live(ENDPOINT_TTL)
                .build(),
        })
    }

    /// Resolve `did:plc` through another directory: for tests, which stand
    /// one up on loopback.
    pub fn with_plc_directory(mut self, origin: &str) -> Result<Self, String> {
        self.plc = Url::parse(origin).map_err(|e| format!("the PLC directory: {e}"))?;
        Ok(self)
    }

    /// From the environment: both variables or neither. One without the other
    /// is a misconfiguration, refused at boot rather than half-applied.
    pub fn from_env() -> Result<Option<Self>, String> {
        let url = std::env::var("BROLLY_APPVIEW_URL")
            .ok()
            .filter(|v| !v.is_empty());
        let did = std::env::var("BROLLY_APPVIEW_DID")
            .ok()
            .filter(|v| !v.is_empty());
        match (url, did) {
            (None, None) => Ok(None),
            (Some(url), Some(did)) => Self::new(&url, &did).map(Some),
            _ => Err(
                "BROLLY_APPVIEW_URL and BROLLY_APPVIEW_DID are set together or not at all".into(),
            ),
        }
    }

    /// The AppView's DID: the `aud` of every service token minted for it.
    pub fn did(&self) -> &str {
        &self.did
    }

    /// Where an `atproto-proxy` target goes: the configured AppView when the
    /// header names it as `bsky_appview`, otherwise the service its DID
    /// document lists.
    pub async fn route(&self, to: &ProxyTo) -> Result<Route, Unresolved> {
        if to.did == self.did && to.service == "bsky_appview" {
            return Ok(Route::Configured);
        }
        let key = format!("{}#{}", to.did, to.service);
        if let Some(origin) = self.endpoints.get(&key).await {
            return Ok(Route::Resolved {
                did: to.did.clone(),
                origin,
            });
        }
        let origin = self.resolve(to).await?;
        self.endpoints.insert(key, origin.clone()).await;
        Ok(Route::Resolved {
            did: to.did.clone(),
            origin,
        })
    }

    /// The service's origin, from the DID's document.
    async fn resolve(&self, to: &ProxyTo) -> Result<Url, Unresolved> {
        let document = self.did_document(&to.did).await?;
        if document.get("id").and_then(|id| id.as_str()) != Some(to.did.as_str()) {
            tracing::debug!(did = %to.did, "the DID document names another DID");
            return Err(Unresolved);
        }
        let short = format!("#{}", to.service);
        let long = format!("{}#{}", to.did, to.service);
        let endpoint = document
            .get("service")
            .and_then(|services| services.as_array())
            .into_iter()
            .flatten()
            .find(|service| {
                service
                    .get("id")
                    .and_then(|id| id.as_str())
                    .is_some_and(|id| id == short || id == long)
            })
            .and_then(|service| service.get("serviceEndpoint"))
            .and_then(|endpoint| endpoint.as_str())
            .ok_or_else(|| {
                tracing::debug!(did = %to.did, service = %to.service, "no such service");
                Unresolved
            })?;
        let origin = Url::parse(endpoint).map_err(|_| Unresolved)?;
        let scheme_ok = origin.scheme() == "https" || self.local && origin.scheme() == "http";
        let bare = matches!(origin.path(), "" | "/")
            && origin.query().is_none()
            && origin.fragment().is_none()
            && origin.username().is_empty()
            && origin.password().is_none()
            && origin.host().is_some();
        if !(scheme_ok && bare) {
            tracing::debug!(did = %to.did, %endpoint, "the service endpoint is not an https origin");
            return Err(Unresolved);
        }
        Ok(origin)
    }

    /// Fetch a DID document: `did:plc` from the directory, `did:web` from the
    /// host's `/.well-known/did.json`. A `did:web` with a port or a path is
    /// refused rather than reached.
    async fn did_document(&self, did: &str) -> Result<serde_json::Value, Unresolved> {
        let url = if let Some(id) = did.strip_prefix("did:plc:") {
            let well_formed = id.len() == 24
                && id
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b));
            if !well_formed {
                return Err(Unresolved);
            }
            // Not `join`: a bare `did:plc:…` parses as an absolute URL.
            let mut url = self.plc.clone();
            url.set_path(&format!("/{did}"));
            url
        } else if let Some(host) = did.strip_prefix("did:web:") {
            let well_formed = !host.is_empty()
                && host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
            if !well_formed {
                return Err(Unresolved);
            }
            Url::parse(&format!("https://{host}/.well-known/did.json")).map_err(|_| Unresolved)?
        } else {
            return Err(Unresolved);
        };

        let mut response = self.resolve_http.get(url).send().await.map_err(|e| {
            tracing::debug!(error = %e, %did, "the DID document could not be fetched");
            Unresolved
        })?;
        if !response.status().is_success() {
            tracing::debug!(status = %response.status(), %did, "no DID document");
            return Err(Unresolved);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Unresolved)? {
            if bytes.len() + chunk.len() > MAX_DID_DOCUMENT {
                tracing::debug!(%did, "the DID document is too large");
                return Err(Unresolved);
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).map_err(|_| Unresolved)
    }

    /// Forward one request and stream the answer back.
    ///
    /// `path_and_query` is the request's own (`/xrpc/{nsid}?…`), joined onto
    /// the route's origin unchanged; `service_token` is the member's
    /// delegation, `None` for an anonymous caller.
    pub async fn forward(
        &self,
        route: &Route,
        method: Method,
        path_and_query: &str,
        headers: &HeaderMap,
        body: Body,
        service_token: Option<String>,
    ) -> Response {
        let origin = match route {
            Route::Configured => &self.origin,
            Route::Resolved { origin, .. } => origin,
        };
        let Ok(url) = origin.join(path_and_query) else {
            return upstream_failure();
        };
        let mut request = self
            .http
            .request(method, url)
            .body(reqwest::Body::wrap_stream(body.into_data_stream()));
        for name in FORWARDED_REQUEST {
            for value in headers.get_all(*name) {
                request = request.header(*name, value);
            }
        }
        // The reference's passthrough: every `x-atproto-*` header.
        for (name, value) in headers {
            if name.as_str().starts_with("x-atproto-") {
                request = request.header(name, value);
            }
        }
        if let Some(token) = service_token {
            request = request.bearer_auth(token);
        }

        let upstream = match request.send().await {
            Ok(upstream) => upstream,
            Err(e) => {
                tracing::warn!(error = %e, upstream = %origin, "the proxied service is unreachable");
                return upstream_failure();
            }
        };

        let mut response = Response::builder().status(upstream.status().as_u16());
        for name in FORWARDED_RESPONSE {
            for value in upstream.headers().get_all(*name) {
                response = response.header(HeaderName::from_static(name), value.as_bytes());
            }
        }
        response
            // The answer is per caller whenever a token went up.
            .header(header::VARY, "Authorization")
            .body(Body::from_stream(upstream.bytes_stream()))
            .unwrap_or_else(|_| upstream_failure())
    }
}

/// The reference's name for "the service behind me failed".
fn upstream_failure() -> Response {
    (
        StatusCode::BAD_GATEWAY,
        axum::Json(json!({
            "error": "UpstreamFailure",
            "message": "the proxied service could not be reached",
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_unprotected_app_bsky_methods_forward() {
        assert!(forwardable("app.bsky.feed.getTimeline"));
        assert!(forwardable("app.bsky.notification.listNotifications"));
        assert!(!forwardable("app.bsky.actor.getPreferences"));
        assert!(!forwardable("app.bsky.actor.putPreferences"));
        assert!(!forwardable("com.atproto.server.getSession"));
        assert!(!forwardable("chat.bsky.convo.listConvos"));
        assert!(!forwardable("app.bskyx.feed.getTimeline"));
    }

    #[test]
    fn account_management_never_forwards_and_chat_is_privileged() {
        assert!(is_protected("com.atproto.server.getSession"));
        assert!(is_protected("COM.ATPROTO.server.getsession"));
        assert!(is_protected("com.atproto.identity.signPlcOperation"));
        assert!(!is_protected("chat.bsky.convo.listConvos"));
        assert!(is_privileged("chat.bsky.convo.listConvos"));
        assert!(!is_privileged("app.bsky.feed.getTimeline"));
    }

    #[test]
    fn the_proxy_header_is_one_did_and_one_service() {
        assert_eq!(
            parse_proxy_header("did:web:api.bsky.chat#bsky_chat"),
            Some(ProxyTo {
                did: "did:web:api.bsky.chat".into(),
                service: "bsky_chat".into()
            })
        );
        for bad in [
            "did:web:api.bsky.chat",
            "#bsky_chat",
            "did:web:api.bsky.chat#",
            "did:web:api.bsky.chat#a#b",
            "did:web:api.bsky.chat #bsky_chat",
        ] {
            assert_eq!(parse_proxy_header(bad), None, "{bad}");
        }
    }

    #[test]
    fn configuration_is_an_https_origin_and_a_bare_did() {
        crate::tls::install_crypto_provider();
        assert!(AppView::new("https://api.bsky.app", "did:web:api.bsky.app").is_ok());
        for (url, did) in [
            ("http://api.bsky.app", "did:web:api.bsky.app"),
            ("https://api.bsky.app/xrpc", "did:web:api.bsky.app"),
            ("https://api.bsky.app?x=1", "did:web:api.bsky.app"),
            ("https://api.bsky.app", "did:web:api.bsky.app#bsky_appview"),
            ("https://api.bsky.app", "api.bsky.app"),
            ("not a url", "did:web:api.bsky.app"),
        ] {
            assert!(AppView::new(url, did).is_err(), "{url} {did}");
        }
    }
}
