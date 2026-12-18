//! The Instance entity, and the endpoints we answer emptily rather than not at
//! all.
//!
//! **`configuration` is the honest part.** Clients read it before showing a
//! composer, and hide what the instance says it cannot do. Advertising a poll
//! limit we do not honour produces a poll button that silently drops the poll —
//! which is the whole class of defect Phase 6 exists to close. So the numbers
//! here describe what is actually implemented, and the unimplemented features
//! are advertised as absent.
//!
//! The stub list is the same principle applied to routing. Clients poll a dozen
//! endpoints unconditionally at startup; the predecessor let those fall through
//! to the LDP router, which answered with RDF and HTML. An empty array is a
//! true answer — there are no bookmarks — where an HTML error page is a lie in
//! a shape the client cannot even parse.

use serde_json::{Value, json};

/// The longest post we accept. Mastodon's own default, which is what clients
/// assume when the field is missing anyway.
pub const MAX_CHARACTERS: usize = 500;

/// Attachments per post.
pub const MAX_MEDIA_ATTACHMENTS: usize = 4;

/// Endpoints that exist, are empty, and are honest about it.
///
/// Every one of these is polled by mainstream clients at startup. Returning the
/// empty shape means the client renders an empty tab; letting the request fall
/// through to another router means it renders an error, or worse, tries to
/// parse RDF as JSON.
///
/// Each entry is `(path, empty body)`. They are deleted one by one as real
/// implementations land — none of them fakes a *write*.
pub const EMPTY_READS: &[(&str, &str)] = &[
    ("/api/v1/announcements", "[]"),
    ("/api/v1/trends/tags", "[]"),
    ("/api/v1/trends/statuses", "[]"),
    ("/api/v1/trends/links", "[]"),
    ("/api/v2/suggestions", "[]"),
    ("/api/v1/scheduled_statuses", "[]"),
];

/// What `/api/v1/favourites` answered as a stub, and still answers with
/// Mastodon Tier 1 off (spec T14): the path is routed now, so it can't stay
/// in [`EMPTY_READS`].
pub const FAVOURITES_OFF: &str = "[]";
/// `/api/v1/conversations` with Tier 1 off, as above.
pub const CONVERSATIONS_OFF: &str = "[]";
/// `GET /api/v1/bookmarks` with Tier 2 off (spec 2026-12-18, T11): the old
/// stub, served by the routed handler.
pub const BOOKMARKS_OFF: &str = "[]";
/// `GET /api/v1/lists` with Tier 2 off: the old stub, served by the routed
/// handler (spec 2026-12-18, T5).
pub const LISTS_OFF: &str = "[]";
/// `GET /api/v1/filters` and `/api/v2/filters` with Tier 2 off (T7).
pub const FILTERS_OFF: &str = "[]";
/// `GET /api/v1/scheduled_statuses` with Tier 2 off (T8).
pub const SCHEDULED_OFF: &str = "[]";
/// `GET /api/v1/markers` with Tier 1 off, as above. An object, not an array:
/// clients index into it by timeline name.
pub const MARKERS_OFF: &str = "{}";

/// How many statuses a member may pin (spec T13), advertised with Tier 1 on.
pub const MAX_PINNED_STATUSES: usize = 5;

/// Endpoints served without a token.
///
/// `custom_emojis` is fetched *before* login by most clients, so requiring auth
/// makes the login screen itself show an error.
pub const PUBLIC_EMPTY_READS: &[(&str, &str)] = &[("/api/v1/custom_emojis", "[]")];

/// The Mastodon switches the instance entities reflect (spec 2026-12-18,
/// T10). The default is every switch off: today's answer.
#[derive(Debug, Clone, Default)]
pub struct Tiers {
    pub tier_1: bool,
    pub tier_2: bool,
    /// Streaming on: the `wss://` origin clients connect to.
    pub streaming: Option<String>,
    /// Push on: the VAPID public key, base64url.
    pub vapid_key: Option<String>,
}

impl Tiers {
    /// Tier 1 alone, as before Tier 2.
    pub fn tier_1(tier_1: bool) -> Self {
        Tiers {
            tier_1,
            ..Default::default()
        }
    }
}

/// How many tags a member may feature on their profile (spec T6).
pub const MAX_FEATURED_TAGS: usize = 10;
/// How many accounts a member may endorse (spec T6), enforced, not advertised.
pub const MAX_PINNED_ACCOUNTS: usize = 50;
/// Poll limits (spec T4, T10), advertised and enforced with Tier 2 on.
pub const POLL_MAX_OPTIONS: usize = 4;
pub const POLL_MAX_CHARACTERS_PER_OPTION: usize = 50;
pub const POLL_MIN_EXPIRATION: i64 = 300;
pub const POLL_MAX_EXPIRATION: i64 = 2_629_746;

/// What the instance can actually do. `max_pinned_statuses` is emitted only
/// with Tier 1 on (spec T14), so the off answer is today's byte for byte.
#[cfg(test)]
fn configuration(tier_1: bool) -> Value {
    configuration_for(&Tiers::tier_1(tier_1))
}

/// [`configuration`] for every switch (spec 2026-12-18, T10).
fn configuration_for(tiers: &Tiers) -> Value {
    let tier_1 = tiers.tier_1;
    let mut config = json!({
        "urls": {},
        "accounts": {
            "max_featured_tags": 0,
        },
        "statuses": {
            "max_characters": MAX_CHARACTERS,
            "max_media_attachments": MAX_MEDIA_ATTACHMENTS,
            // Link previews are not generated, so a URL costs its own length.
            "characters_reserved_per_url": 23,
        },
        "media_attachments": {
            // A subset of the server's media allow-list (spec 4, H2), pinned by
            // a test below: what a client offers in the composer is what we
            // both advertise and store. The allow-list itself is wider — audio,
            // video, PDFs — because a Solid client can PUT any of it.
            "supported_mime_types": [
                "image/jpeg", "image/png", "image/gif", "image/webp",
            ],
            // The enforced limit, not a promise about it (spec 4, H3): the
            // pod and media routes carry a `DefaultBodyLimit` of this same
            // constant, and the test below fails if the two drift apart.
            "image_size_limit": brolly_domain::media::MAX_UPLOAD_BYTES,
            "image_matrix_limit": 16_777_216,
            // Video is not transcoded, so it is not advertised.
            "video_size_limit": 0,
            "video_frame_rate_limit": 0,
            "video_matrix_limit": 0,
        },
        // Polls are not implemented. Zeroes here are what make a client hide
        // the poll composer instead of offering one that drops the poll.
        "polls": {
            "max_options": 0,
            "max_characters_per_option": 0,
            "min_expiration": 0,
            "max_expiration": 0,
        },
        "translation": {"enabled": false},
    });
    if tier_1 {
        config["accounts"]["max_pinned_statuses"] = json!(MAX_PINNED_STATUSES);
    }
    if tiers.tier_2 {
        config["accounts"]["max_featured_tags"] = json!(MAX_FEATURED_TAGS);
        config["polls"] = json!({
            "max_options": POLL_MAX_OPTIONS,
            "max_characters_per_option": POLL_MAX_CHARACTERS_PER_OPTION,
            "min_expiration": POLL_MIN_EXPIRATION,
            "max_expiration": POLL_MAX_EXPIRATION,
        });
    }
    if let Some(streaming) = &tiers.streaming {
        config["urls"]["streaming"] = json!(streaming);
    }
    if let Some(key) = &tiers.vapid_key {
        config["vapid"] = json!({"public_key": key});
    }
    config
}

/// `GET /api/v2/instance` — the modern shape (Mastodon 4.x).
pub fn instance_v2(domain: &str, title: &str, description: &str, users: i64, posts: i64) -> Value {
    instance_v2_with(domain, title, description, users, posts, false)
}

/// [`instance_v2`], with Mastodon Tier 1 on or off.
pub fn instance_v2_with(
    domain: &str,
    title: &str,
    description: &str,
    users: i64,
    posts: i64,
    tier_1: bool,
) -> Value {
    instance_v2_for(
        domain,
        title,
        description,
        users,
        posts,
        &Tiers::tier_1(tier_1),
    )
}

/// [`instance_v2`], with every Mastodon switch (spec 2026-12-18, T10).
pub fn instance_v2_for(
    domain: &str,
    title: &str,
    description: &str,
    users: i64,
    posts: i64,
    tiers: &Tiers,
) -> Value {
    json!({
        "domain": domain,
        "title": title,
        "version": concat!("4.2.0 (compatible; brolly ", env!("CARGO_PKG_VERSION"), ")"),
        "source_url": "https://github.com/",
        "description": description,
        "usage": {"users": {"active_month": users}},
        "thumbnail": {"url": format!("https://{domain}/static/thumbnail.png")},
        "languages": ["en"],
        "configuration": configuration_for(tiers),
        // Invite-only, and said in the field clients actually read.
        "registrations": {
            "enabled": false,
            "approval_required": false,
            "message": Value::Null,
        },
        "contact": {"email": Value::Null, "account": Value::Null},
        "rules": [],
        "stats": {"user_count": users, "status_count": posts, "domain_count": 1},
    })
}

/// `GET /api/v1/instance` — the legacy shape, still requested by older clients.
///
/// Kept because a client that gets a 404 here often refuses to continue at all,
/// and the cost of both is one function.
pub fn instance_v1(domain: &str, title: &str, description: &str, users: i64, posts: i64) -> Value {
    instance_v1_with(domain, title, description, users, posts, false)
}

/// [`instance_v1`], with Mastodon Tier 1 on or off.
pub fn instance_v1_with(
    domain: &str,
    title: &str,
    description: &str,
    users: i64,
    posts: i64,
    tier_1: bool,
) -> Value {
    instance_v1_for(
        domain,
        title,
        description,
        users,
        posts,
        &Tiers::tier_1(tier_1),
    )
}

/// [`instance_v1`], with every Mastodon switch (spec 2026-12-18, T10).
pub fn instance_v1_for(
    domain: &str,
    title: &str,
    description: &str,
    users: i64,
    posts: i64,
    tiers: &Tiers,
) -> Value {
    let mut urls = json!({});
    if let Some(streaming) = &tiers.streaming {
        urls["streaming_api"] = json!(streaming);
    }
    json!({
        "uri": domain,
        "title": title,
        "short_description": description,
        "description": description,
        "email": Value::Null,
        "version": concat!("4.2.0 (compatible; brolly ", env!("CARGO_PKG_VERSION"), ")"),
        "urls": urls,
        "stats": {"user_count": users, "status_count": posts, "domain_count": 1},
        "thumbnail": format!("https://{domain}/static/thumbnail.png"),
        "languages": ["en"],
        "registrations": false,
        "approval_required": false,
        "invites_enabled": true,
        "configuration": configuration_for(tiers),
        "rules": [],
    })
}

/// Mastodon's error body. Clients parse `error`; anything else — an HTML page
/// especially — surfaces as an unexplained failure.
pub fn error(message: &str) -> Value {
    json!({"error": message})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unimplemented_features_are_advertised_as_unavailable() {
        // The point of the whole module: a client must be able to tell what
        // *not* to offer. A poll composer that silently drops the poll is the
        // exact defect class Phase 6 closes.
        let config = configuration(false);
        assert_eq!(config["polls"]["max_options"], 0);
        assert_eq!(config["media_attachments"]["video_size_limit"], 0);
        assert_eq!(config["translation"]["enabled"], false);
    }

    #[test]
    fn the_limits_we_advertise_are_the_ones_we_enforce() {
        let config = configuration(false);
        assert_eq!(config["statuses"]["max_characters"], MAX_CHARACTERS);
        assert_eq!(
            config["statuses"]["max_media_attachments"],
            MAX_MEDIA_ATTACHMENTS
        );
        // H3 (spec 4): the advertised image size limit is the same constant the
        // pod and media routes enforce. Before this, the number here was a
        // promise nothing kept.
        assert_eq!(
            config["media_attachments"]["image_size_limit"],
            brolly_domain::media::MAX_UPLOAD_BYTES
        );
    }

    #[test]
    fn the_advertised_supported_types_are_a_subset_of_what_the_server_stores() {
        // H2 (spec 4): every type the instance advertises is one the server
        // stores, so a client that offers the composer's formats never hits a
        // 415 it was told nothing about. A subset, not equality: the
        // allow-list is the Solid surface's too, and it is wider.
        let config = configuration(false);
        let advertised = config["media_attachments"]["supported_mime_types"]
            .as_array()
            .expect("a list");
        assert!(
            !advertised.is_empty(),
            "an empty advertisement hides the composer"
        );
        for media_type in advertised {
            let media_type = media_type.as_str().expect("a string");
            assert!(
                brolly_domain::media::is_allowed_media_type(media_type),
                "{media_type} is advertised but not stored"
            );
        }
    }

    #[test]
    fn registration_is_advertised_as_closed_in_both_shapes() {
        // Invite-only. Saying otherwise puts us in the signup lists that spam
        // registrations come from.
        let v2 = instance_v2("brolly.test", "Brolly", "", 1, 0);
        assert_eq!(v2["registrations"]["enabled"], false);

        let v1 = instance_v1("brolly.test", "Brolly", "", 1, 0);
        assert_eq!(v1["registrations"], false);
    }

    #[test]
    fn the_version_claims_mastodon_compatibility_and_names_us() {
        // Clients gate features on the version string. Claiming 4.2 says which
        // API surface to expect; the parenthetical keeps it honest about what
        // is actually serving.
        for shape in [
            instance_v2("brolly.test", "Brolly", "", 1, 0),
            instance_v1("brolly.test", "Brolly", "", 1, 0),
        ] {
            let version = shape["version"].as_str().expect("a version");
            assert!(version.starts_with("4."), "got {version}");
            assert!(version.contains("brolly"), "got {version}");
        }
    }

    #[test]
    fn every_stub_is_valid_json_of_the_shape_clients_expect() {
        for (path, body) in EMPTY_READS.iter().chain(PUBLIC_EMPTY_READS) {
            let parsed: Value =
                serde_json::from_str(body).unwrap_or_else(|e| panic!("{path}: {e}"));
            assert!(
                parsed.is_array() || parsed.is_object(),
                "{path} must be an array or object, got {body}"
            );
        }
    }

    #[test]
    fn custom_emojis_is_public_because_clients_fetch_it_before_login() {
        // Requiring a token here makes the login screen itself show an error.
        assert!(
            PUBLIC_EMPTY_READS
                .iter()
                .any(|(path, _)| *path == "/api/v1/custom_emojis")
        );
        assert!(
            !EMPTY_READS
                .iter()
                .any(|(path, _)| *path == "/api/v1/custom_emojis"),
            "custom_emojis must not also be behind auth"
        );
    }

    #[test]
    fn the_stub_list_is_pinned() {
        // Favourites, conversations and markers are routed now (spec T14),
        // and lists and filters (Tier 2, spec 2026-12-18, T5, T7), so a path
        // cannot be stubbed and routed both.
        let paths: Vec<&str> = EMPTY_READS.iter().map(|(path, _)| *path).collect();
        assert_eq!(
            paths,
            [
                "/api/v1/announcements",
                "/api/v1/trends/tags",
                "/api/v1/trends/statuses",
                "/api/v1/trends/links",
                "/api/v2/suggestions",
                "/api/v1/scheduled_statuses",
            ]
        );
    }

    #[test]
    fn max_pinned_statuses_is_advertised_only_with_tier_1() {
        assert!(
            configuration(false)["accounts"]
                .get("max_pinned_statuses")
                .is_none()
        );
        assert_eq!(
            configuration(true)["accounts"]["max_pinned_statuses"],
            MAX_PINNED_STATUSES
        );
    }

    #[test]
    fn no_stub_shadows_a_real_endpoint() {
        // A stub mounted over something implemented would silently return
        // nothing forever.
        const REAL: [&str; 9] = [
            "/api/v1/favourites",
            "/api/v1/conversations",
            "/api/v1/markers",
            "/api/v1/instance",
            "/api/v2/instance",
            "/api/v1/timelines/home",
            "/api/v1/timelines/public",
            "/api/v1/statuses",
            "/api/v1/accounts/relationships",
        ];
        for (path, _) in EMPTY_READS.iter().chain(PUBLIC_EMPTY_READS) {
            assert!(!REAL.contains(path), "{path} is stubbed but implemented");
        }
    }
}
