//! Inter-service auth: short-lived JWTs scoped to a single method.
//!
//! When a PDS calls another service on a member's behalf — an AppView, a
//! labeler, a relay — it signs a token with the member's repo key. The receiver
//! resolves the DID, finds the same `did:key` published in the PLC document,
//! and verifies. No shared secret, no registration, no key exchange: the
//! identity that signs commits is the identity that makes the call.
//!
//! **`lxm` is the reason this is safe to hand out.** It names the one method
//! the token authorizes. Without it a token minted so an AppView could read a
//! profile would equally authorize deleting a repo, and the holder would be
//! whichever service you last talked to. Scope is not advisory here; a token
//! presented at the wrong method is refused.
//!
//! Signed with `ES256K` (secp256k1) — the repo key's curve — not the `ES256`
//! the Solid provider uses. Two curves in one codebase is a real hazard, so the
//! header names which one and the verifier checks it rather than assuming.

use atrium_api::types::string::{Did, Nsid};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use serde_json::json;

use crate::keys::SigningKey;

/// How long a service token lives by default.
///
/// One minute. These are minted per call and travel to a service that is about
/// to use them immediately; a longer window is replay surface with no benefit.
pub const TTL_SECONDS: i64 = 60;

/// The furthest-out `exp` a caller may name (stage 2, D).
///
/// Five minutes. The lexicon leaves the bound to the server ("may enforce
/// certain time bounds"); an unbounded server-signed `lxm`-scoped token is a
/// replay surface the default exists to avoid, and the ceiling is the same
/// scale the default commits to.
pub const MAX_EXP_SECONDS: i64 = 300;

/// With `lxm` named, a caller may ask for up to an hour (the reference's
/// bound; bsky.app asks 30 minutes for video, stage 4d, spec P5, D6). Behind
/// the switch: the server applies it only with `media_sync`.
pub const MAX_EXP_SECONDS_WITH_METHOD: i64 = 3600;

/// The one method an inbound service token may call here (stage 4d, P5).
pub const UPLOAD_BLOB: &str = "com.atproto.repo.uploadBlob";

/// The lexicon's `aud` parameter: a DID, optionally `did#serviceId` naming
/// one of the DID's services (the PLC document's `services` map is where the
/// fragment resolves).
///
/// The fragment is not part of the DID syntax — atrium's `Did` grammar
/// refuses it — so it is split off before validation and survives into the
/// token's `aud`, which is how the receiver binds to the exact service
/// rather than the DID as a whole.
pub fn valid_audience(aud: &str) -> bool {
    let (did, fragment) = match aud.split_once('#') {
        Some((did, fragment)) => (did, Some(fragment)),
        None => (aud, None),
    };
    Did::new(did.to_string()).is_ok() && fragment.is_none_or(|f| !f.is_empty())
}

/// The lexicon's `lxm` parameter: an NSID, validated with atrium's own
/// grammar the way the repo write path validates collections.
pub fn valid_method(lxm: &str) -> bool {
    Nsid::new(lxm.to_string()).is_ok()
}

#[derive(Debug, PartialEq, Eq)]
pub enum ServiceAuthError {
    Malformed(String),
    /// The algorithm was not the repo key's curve.
    WrongAlgorithm(String),
    BadSignature,
    Expired,
    /// Issued for a different service.
    WrongAudience {
        expected: String,
        found: String,
    },
    /// Issued for a different method — the `lxm` mismatch.
    WrongMethod {
        expected: String,
        found: String,
    },
}

impl std::fmt::Display for ServiceAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ServiceAuthError::Malformed(m) => write!(f, "malformed service token: {m}"),
            ServiceAuthError::WrongAlgorithm(a) => write!(f, "unexpected algorithm {a}"),
            ServiceAuthError::BadSignature => write!(f, "signature does not verify"),
            ServiceAuthError::Expired => write!(f, "service token has expired"),
            ServiceAuthError::WrongAudience { expected, found } => {
                write!(f, "token is for {found}, not {expected}")
            }
            ServiceAuthError::WrongMethod { expected, found } => {
                write!(f, "token authorizes {found}, not {expected}")
            }
        }
    }
}

impl std::error::Error for ServiceAuthError {}

/// What a verified service token establishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceClaims {
    /// The member the call is on behalf of.
    pub issuer: String,
    /// The service being called.
    pub audience: String,
    /// The single method authorized.
    pub method: String,
}

/// Mint a token for one call to one method.
///
/// `exp` is absolute — `getServiceAuth` bounds it to `now + MAX_EXP_SECONDS`
/// (stage 2, D) — and `method` is `None` when the caller names no `lxm`, in
/// which case the token carries no `lxm` claim and the verifier decides what
/// that authorizes. `now` is passed rather than read so expiry is testable
/// without sleeping.
pub fn issue(
    key: &SigningKey,
    issuer_did: &str,
    audience_did: &str,
    method: Option<&str>,
    exp: i64,
    now: i64,
) -> Result<String, ServiceAuthError> {
    // `typ: JWT` and the curve named explicitly. A verifier that assumes the
    // algorithm is how curve confusion gets in.
    let header = json!({"alg": "ES256K", "typ": "JWT"});
    let mut claims = json!({
        "iss": issuer_did,
        "aud": audience_did,
        "iat": now,
        "exp": exp,
        // A nonce, so two tokens for the same call in the same second differ
        // and a receiver can deduplicate.
        "jti": B64.encode(rand::random::<[u8; 16]>()),
    });
    if let Some(method) = method {
        claims["lxm"] = json!(method);
    }

    let signed = format!(
        "{}.{}",
        B64.encode(
            serde_json::to_vec(&header).map_err(|e| ServiceAuthError::Malformed(e.to_string()))?
        ),
        B64.encode(
            serde_json::to_vec(&claims).map_err(|e| ServiceAuthError::Malformed(e.to_string()))?
        )
    );
    let signature = key
        .sign(signed.as_bytes())
        .map_err(|e| ServiceAuthError::Malformed(e.to_string()))?;

    Ok(format!("{signed}.{}", B64.encode(signature)))
}

/// Verify a token, against the issuer's published `did:key`.
///
/// `expected_audience` and `expected_method` are both required. A verifier that
/// checks the signature and not the scope has verified that *someone* signed
/// something, which is not the question being asked.
pub fn verify(
    token: &str,
    issuer_did_key: &str,
    expected_audience: &str,
    expected_method: &str,
    now: i64,
) -> Result<ServiceClaims, ServiceAuthError> {
    verify_any(
        token,
        issuer_did_key,
        &[expected_audience],
        expected_method,
        now,
    )
}

/// [`verify`], accepting any of `audiences` (stage 4d, P5: our service DID,
/// bare or with its `#atproto_pds` fragment).
pub fn verify_any(
    token: &str,
    issuer_did_key: &str,
    audiences: &[&str],
    expected_method: &str,
    now: i64,
) -> Result<ServiceClaims, ServiceAuthError> {
    let mut parts = token.split('.');
    let (Some(header_b64), Some(claims_b64), Some(signature_b64), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(ServiceAuthError::Malformed(
            "expected three JWT segments".into(),
        ));
    };

    let header: serde_json::Value = serde_json::from_slice(
        &B64.decode(header_b64)
            .map_err(|e| ServiceAuthError::Malformed(e.to_string()))?,
    )
    .map_err(|e| ServiceAuthError::Malformed(e.to_string()))?;

    // Checked, not assumed: this codebase already signs with two curves.
    if header["alg"] != "ES256K" {
        return Err(ServiceAuthError::WrongAlgorithm(
            header["alg"].as_str().unwrap_or_default().to_string(),
        ));
    }

    let signature = B64
        .decode(signature_b64)
        .map_err(|e| ServiceAuthError::Malformed(e.to_string()))?;
    atrium_crypto::verify::verify_signature(
        issuer_did_key,
        format!("{header_b64}.{claims_b64}").as_bytes(),
        &signature,
    )
    .map_err(|_| ServiceAuthError::BadSignature)?;

    let claims: serde_json::Value = serde_json::from_slice(
        &B64.decode(claims_b64)
            .map_err(|e| ServiceAuthError::Malformed(e.to_string()))?,
    )
    .map_err(|e| ServiceAuthError::Malformed(e.to_string()))?;

    match claims["exp"].as_i64() {
        Some(exp) if exp <= now => return Err(ServiceAuthError::Expired),
        Some(_) => {}
        None => return Err(ServiceAuthError::Malformed("exp is required".into())),
    }

    let audience = claims["aud"].as_str().unwrap_or_default().to_string();
    if !audiences.contains(&audience.as_str()) {
        return Err(ServiceAuthError::WrongAudience {
            expected: audiences.join(" or "),
            found: audience,
        });
    }

    let method = claims["lxm"].as_str().unwrap_or_default().to_string();
    if method != expected_method {
        return Err(ServiceAuthError::WrongMethod {
            expected: expected_method.to_string(),
            found: method,
        });
    }

    Ok(ServiceClaims {
        issuer: claims["iss"].as_str().unwrap_or_default().to_string(),
        audience,
        method,
    })
}

/// A JWT's claims, decoded without verifying anything: the middle of three
/// base64url segments. Not credential parsing (no `Authorization` header is
/// read here); the caller verifies before trusting a word of it.
fn payload(token: &str) -> Option<serde_json::Value> {
    let mut parts = token.split('.');
    let (Some(_), Some(claims), Some(_), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    serde_json::from_slice(&B64.decode(claims).ok()?).ok()
}

/// The reference's `isDefinitelyServiceAuth`: a JWT whose payload has an
/// `lxm`. A session JWT has none.
pub fn is_service_token(token: &str) -> bool {
    payload(token).is_some_and(|claims| claims.get("lxm").is_some_and(serde_json::Value::is_string))
}

/// The six refusals of an inbound service token, by their XRPC names (all
/// 401, stage 4d, spec P5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Inbound {
    BadJwt,
    BadJwtIss,
    BadJwtSignature,
    JwtExpired,
    BadJwtAudience,
    BadJwtLexiconMethod,
}

impl Inbound {
    /// The XRPC error name.
    pub fn error(self) -> &'static str {
        match self {
            Inbound::BadJwt => "BadJwt",
            Inbound::BadJwtIss => "BadJwtIss",
            Inbound::BadJwtSignature => "BadJwtSignature",
            Inbound::JwtExpired => "JwtExpired",
            Inbound::BadJwtAudience => "BadJwtAudience",
            Inbound::BadJwtLexiconMethod => "BadJwtLexiconMethod",
        }
    }
}

/// The unverified `iss`, to find the key to verify against: a string with
/// no `#`. Anything else is `BadJwt`.
pub fn unverified_issuer(token: &str) -> Result<String, Inbound> {
    payload(token)
        .and_then(|claims| claims.get("iss")?.as_str().map(str::to_string))
        .filter(|iss| !iss.is_empty() && !iss.contains('#'))
        .ok_or(Inbound::BadJwt)
}

/// Verify an inbound service token against the issuer's own `did:key`, for
/// one of `audiences` and `uploadBlob` only (stage 4d, P5).
pub fn verify_inbound(
    token: &str,
    issuer_did_key: &str,
    audiences: &[&str],
    now: i64,
) -> Result<ServiceClaims, Inbound> {
    verify_any(token, issuer_did_key, audiences, UPLOAD_BLOB, now).map_err(|e| match e {
        ServiceAuthError::Malformed(_) | ServiceAuthError::WrongAlgorithm(_) => Inbound::BadJwt,
        ServiceAuthError::BadSignature => Inbound::BadJwtSignature,
        ServiceAuthError::Expired => Inbound::JwtExpired,
        ServiceAuthError::WrongAudience { .. } => Inbound::BadJwtAudience,
        ServiceAuthError::WrongMethod { .. } => Inbound::BadJwtLexiconMethod,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ISSUER: &str = "did:plc:aaaaaaaaaaaaaaaaaaaaaaaa";
    const AUDIENCE: &str = "did:web:api.bsky.app";
    const METHOD: &str = "app.bsky.actor.getProfile";
    const NOW: i64 = 1_724_000_000;

    /// The common shape: minted with the default lifetime, 60 s out.
    fn minted(key: &SigningKey) -> String {
        issue(key, ISSUER, AUDIENCE, Some(METHOD), NOW + TTL_SECONDS, NOW).expect("issue")
    }

    #[test]
    fn a_token_verifies_against_the_issuers_published_key() {
        // The whole model: no shared secret, no registration. The key that
        // signs commits is the key that makes the call.
        let key = SigningKey::generate();
        let token = minted(&key);

        let claims = verify(&token, &key.did_key(), AUDIENCE, METHOD, NOW).expect("verify");
        assert_eq!(claims.issuer, ISSUER);
        assert_eq!(claims.audience, AUDIENCE);
        assert_eq!(claims.method, METHOD);
    }

    #[test]
    fn a_token_for_one_method_does_not_authorize_another() {
        // The reason `lxm` exists. Without it, a token minted so an AppView
        // could read a profile would equally authorize deleting the repo.
        let key = SigningKey::generate();
        let token = minted(&key);

        assert_eq!(
            verify(
                &token,
                &key.did_key(),
                AUDIENCE,
                "com.atproto.repo.deleteRecord",
                NOW
            ),
            Err(ServiceAuthError::WrongMethod {
                expected: "com.atproto.repo.deleteRecord".into(),
                found: METHOD.into(),
            })
        );
    }

    #[test]
    fn a_token_for_one_service_does_not_authorize_another() {
        // Otherwise the holder is whichever service you last talked to.
        let key = SigningKey::generate();
        let token = minted(&key);

        assert!(matches!(
            verify(&token, &key.did_key(), "did:web:evil.example", METHOD, NOW),
            Err(ServiceAuthError::WrongAudience { .. })
        ));
    }

    #[test]
    fn a_token_expires() {
        let key = SigningKey::generate();
        let token = minted(&key);

        assert_eq!(
            verify(
                &token,
                &key.did_key(),
                AUDIENCE,
                METHOD,
                NOW + TTL_SECONDS + 1
            ),
            Err(ServiceAuthError::Expired)
        );
        // And is still good just inside the window.
        assert!(
            verify(
                &token,
                &key.did_key(),
                AUDIENCE,
                METHOD,
                NOW + TTL_SECONDS - 1
            )
            .is_ok()
        );
    }

    #[test]
    fn the_window_is_short_because_these_are_minted_per_call() {
        // `black_box` so the comparison is not folded away — the same trap
        // the federation tripwire hit. A budget assertion that optimizes to
        // nothing is worse than no assertion, because it reads as covered.
        assert!(
            std::hint::black_box(TTL_SECONDS) <= 60,
            "a long-lived service token is replay surface with no benefit"
        );
    }

    #[test]
    fn another_key_cannot_forge_a_token() {
        let key = SigningKey::generate();
        let impostor = SigningKey::generate();
        let token = minted(&impostor);

        assert_eq!(
            verify(&token, &key.did_key(), AUDIENCE, METHOD, NOW),
            Err(ServiceAuthError::BadSignature)
        );
    }

    #[test]
    fn a_tampered_claim_invalidates_the_signature() {
        // Specifically: editing `lxm` to widen the scope must not survive.
        let key = SigningKey::generate();
        let token = minted(&key);

        let mut parts: Vec<&str> = token.split('.').collect();
        let widened = B64.encode(
            serde_json::to_vec(&json!({
                "iss": ISSUER, "aud": AUDIENCE,
                "lxm": "com.atproto.repo.deleteRecord",
                "iat": NOW, "exp": NOW + TTL_SECONDS,
            }))
            .unwrap(),
        );
        parts[1] = &widened;
        let forged = parts.join(".");

        assert_eq!(
            verify(
                &forged,
                &key.did_key(),
                AUDIENCE,
                "com.atproto.repo.deleteRecord",
                NOW
            ),
            Err(ServiceAuthError::BadSignature)
        );
    }

    #[test]
    fn the_curve_is_checked_rather_than_assumed() {
        // This codebase signs with two curves — ES256 for the Solid provider,
        // ES256K here. A verifier that assumes is how curve confusion gets in.
        let key = SigningKey::generate();
        let token = minted(&key);

        let mut parts: Vec<&str> = token.split('.').collect();
        let wrong = B64.encode(serde_json::to_vec(&json!({"alg": "ES256", "typ": "JWT"})).unwrap());
        parts[0] = &wrong;
        let swapped = parts.join(".");

        assert!(matches!(
            verify(&swapped, &key.did_key(), AUDIENCE, METHOD, NOW),
            Err(ServiceAuthError::WrongAlgorithm(_))
        ));
    }

    #[test]
    fn two_tokens_for_the_same_call_differ() {
        // The `jti` nonce, so a receiver can deduplicate.
        let key = SigningKey::generate();
        let first = minted(&key);
        let second = minted(&key);
        assert_ne!(first, second);
    }

    #[test]
    fn an_exp_the_caller_names_is_honored() {
        // `getServiceAuth` passes the caller's `exp` through (stage 2, D);
        // the default is not the only lifetime a token can carry.
        let key = SigningKey::generate();
        let token = issue(&key, ISSUER, AUDIENCE, Some(METHOD), NOW + 120, NOW).unwrap();
        assert!(
            verify(&token, &key.did_key(), AUDIENCE, METHOD, NOW + 119).is_ok(),
            "the caller's exp is the token's exp"
        );
        assert_eq!(
            verify(&token, &key.did_key(), AUDIENCE, METHOD, NOW + 121),
            Err(ServiceAuthError::Expired)
        );
    }

    #[test]
    fn a_token_without_lxm_carries_no_lxm_claim() {
        // The lexicon's `lxm` is optional; absent means the token authorizes
        // no method in particular, and a verifier that expects one refuses it
        // — which is the binding, not a failure to parse.
        let key = SigningKey::generate();
        let token = issue(&key, ISSUER, AUDIENCE, None, NOW + TTL_SECONDS, NOW).unwrap();
        let claims: serde_json::Value =
            serde_json::from_slice(&B64.decode(token.split('.').nth(1).unwrap()).unwrap()).unwrap();
        assert!(claims.get("lxm").is_none(), "got {claims}");
        assert!(matches!(
            verify(&token, &key.did_key(), AUDIENCE, METHOD, NOW),
            Err(ServiceAuthError::WrongMethod { .. })
        ));
    }

    #[test]
    fn the_exp_ceiling_is_five_minutes() {
        // `black_box` so the comparison is not folded away — the same trap
        // the federation tripwire hit. A budget assertion that optimizes to
        // nothing is worse than no assertion, because it reads as covered.
        assert!(
            std::hint::black_box(MAX_EXP_SECONDS) <= 300,
            "an unbounded server-signed token is a replay surface"
        );
    }

    #[test]
    fn an_audience_is_a_did_optionally_naming_a_service() {
        // The lexicon's own spelling: `did#serviceId`, where the fragment
        // names one of the DID's services. The fragment is not DID syntax,
        // so it is split off before atrium's grammar sees the DID.
        assert!(valid_audience("did:plc:aaaaaaaaaaaaaaaaaaaaaaaa"));
        assert!(valid_audience(
            "did:plc:aaaaaaaaaaaaaaaaaaaaaaaa#atproto_pds"
        ));
        assert!(valid_audience("did:web:api.bsky.app"));
        assert!(valid_audience("did:web:api.bsky.app#chat"));
        // Not DIDs at all: a handle, a bare fragment, an empty fragment.
        assert!(!valid_audience("api.bsky.app"));
        assert!(!valid_audience("#atproto_pds"));
        assert!(!valid_audience("did:plc:aaaaaaaaaaaaaaaaaaaaaaaa#"));
    }

    #[test]
    fn a_method_is_an_nsid() {
        // The same grammar the repo write path validates collections with.
        assert!(valid_method("app.bsky.feed.getTimeline"));
        assert!(valid_method("com.atproto.repo.deleteRecord"));
        assert!(!valid_method("not an nsid"));
        assert!(!valid_method(""));
    }

    #[test]
    fn a_malformed_token_is_refused_rather_than_guessed() {
        let key = SigningKey::generate();
        for bad in ["", "not-a-token", "a.b", "a.b.c.d"] {
            assert!(verify(bad, &key.did_key(), AUDIENCE, METHOD, NOW).is_err());
        }
    }

    // --- inbound (stage 4d, P5) ----------------------------------------------------

    const MEMBER: &str = "did:web:alice.brolly.test";
    const SERVICE: &str = "did:web:brolly.test";
    const PDS: &str = "did:web:brolly.test#atproto_pds";

    fn upload_token(key: &SigningKey, aud: &str, lxm: Option<&str>, exp: i64) -> String {
        issue(key, MEMBER, aud, lxm, exp, NOW).expect("issue")
    }

    fn inbound(token: &str, key: &SigningKey) -> Result<ServiceClaims, Inbound> {
        verify_inbound(token, &key.did_key(), &[SERVICE, PDS], NOW)
    }

    #[test]
    fn an_inbound_token_for_our_service_did_verifies() {
        let key = SigningKey::generate();
        let token = upload_token(&key, SERVICE, Some(UPLOAD_BLOB), NOW + 1800);
        let claims = inbound(&token, &key).unwrap();
        assert_eq!(claims.issuer, MEMBER);
        assert_eq!(claims.method, UPLOAD_BLOB);
    }

    #[test]
    fn the_atproto_pds_fragment_audience_verifies() {
        let key = SigningKey::generate();
        let token = upload_token(&key, PDS, Some(UPLOAD_BLOB), NOW + 60);
        assert!(inbound(&token, &key).is_ok());
    }

    #[test]
    fn the_members_own_did_as_audience_is_bad_jwt_audience() {
        let key = SigningKey::generate();
        let token = upload_token(&key, MEMBER, Some(UPLOAD_BLOB), NOW + 60);
        assert_eq!(inbound(&token, &key), Err(Inbound::BadJwtAudience));
    }

    #[test]
    fn a_wrong_lxm_is_bad_jwt_lexicon_method() {
        let key = SigningKey::generate();
        let token = upload_token(
            &key,
            SERVICE,
            Some("com.atproto.repo.deleteRecord"),
            NOW + 60,
        );
        assert_eq!(inbound(&token, &key), Err(Inbound::BadJwtLexiconMethod));
    }

    #[test]
    fn a_missing_lxm_is_bad_jwt_lexicon_method() {
        let key = SigningKey::generate();
        let token = upload_token(&key, SERVICE, None, NOW + 60);
        assert_eq!(inbound(&token, &key), Err(Inbound::BadJwtLexiconMethod));
    }

    #[test]
    fn an_expired_token_is_jwt_expired() {
        let key = SigningKey::generate();
        let token = upload_token(&key, SERVICE, Some(UPLOAD_BLOB), NOW);
        assert_eq!(inbound(&token, &key), Err(Inbound::JwtExpired));
    }

    #[test]
    fn a_token_signed_by_another_key_is_bad_jwt_signature() {
        let key = SigningKey::generate();
        let other = SigningKey::generate();
        let token = upload_token(&other, SERVICE, Some(UPLOAD_BLOB), NOW + 60);
        assert_eq!(inbound(&token, &key), Err(Inbound::BadJwtSignature));
    }

    #[test]
    fn an_es256_header_is_bad_jwt() {
        let key = SigningKey::generate();
        let token = upload_token(&key, SERVICE, Some(UPLOAD_BLOB), NOW + 60);
        let mut parts: Vec<&str> = token.split('.').collect();
        let header = B64.encode(br#"{"alg":"ES256","typ":"JWT"}"#);
        parts[0] = &header;
        assert_eq!(inbound(&parts.join("."), &key), Err(Inbound::BadJwt));
        assert_eq!(inbound("not.a.jwt", &key), Err(Inbound::BadJwt));
    }

    #[test]
    fn is_service_token_needs_lxm() {
        let key = SigningKey::generate();
        assert!(is_service_token(&upload_token(
            &key,
            SERVICE,
            Some(UPLOAD_BLOB),
            NOW + 60
        )));
        assert!(!is_service_token(&upload_token(
            &key,
            SERVICE,
            None,
            NOW + 60
        )));
        // A legacy HS256 session JWT: no `lxm`.
        let session = format!(
            "{}.{}.{}",
            B64.encode(br#"{"alg":"HS256","typ":"JWT"}"#),
            B64.encode(br#"{"sub":"did:web:alice.brolly.test","scope":"com.atproto.access"}"#),
            B64.encode(b"signature")
        );
        assert!(!is_service_token(&session));
        assert!(!is_service_token("opaque-token"));
    }

    #[test]
    fn unverified_issuer_refuses_a_fragment_and_a_missing_iss() {
        let key = SigningKey::generate();
        assert_eq!(
            unverified_issuer(&upload_token(&key, SERVICE, Some(UPLOAD_BLOB), NOW + 60)),
            Ok(MEMBER.to_string())
        );
        let with_fragment = issue(
            &key,
            "did:web:alice.brolly.test#x",
            SERVICE,
            Some(UPLOAD_BLOB),
            NOW + 60,
            NOW,
        )
        .unwrap();
        assert_eq!(unverified_issuer(&with_fragment), Err(Inbound::BadJwt));
        let no_iss = format!(
            "{}.{}.{}",
            B64.encode(br#"{"alg":"ES256K"}"#),
            B64.encode(br#"{"aud":"did:web:brolly.test"}"#),
            B64.encode(b"sig")
        );
        assert_eq!(unverified_issuer(&no_iss), Err(Inbound::BadJwt));
        assert_eq!(unverified_issuer("garbage"), Err(Inbound::BadJwt));
    }

    #[test]
    fn verify_still_takes_one_audience() {
        let key = SigningKey::generate();
        let token = upload_token(&key, SERVICE, Some(UPLOAD_BLOB), NOW + 60);
        assert!(verify(&token, &key.did_key(), SERVICE, UPLOAD_BLOB, NOW).is_ok());
        assert!(matches!(
            verify(&token, &key.did_key(), PDS, UPLOAD_BLOB, NOW),
            Err(ServiceAuthError::WrongAudience { .. })
        ));
    }
}
