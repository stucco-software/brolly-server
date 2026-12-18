//! Canonical vocabulary terms.
//!
//! AS2 plus FOAF/vCard is the canonical layer (decision D7). Our own namespace
//! covers only what neither provides — the faithful-layer structural markers.

/// ActivityStreams 2.0. Canonical form is **https**; see [`crate::iri`] for why
/// that matters and what happens to the `http` variant.
pub const AS2: &str = "https://www.w3.org/ns/activitystreams#";
pub const FOAF: &str = "http://xmlns.com/foaf/0.1/";
pub const VCARD: &str = "http://www.w3.org/2006/vcard/ns#";
pub const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
pub const XSD: &str = "http://www.w3.org/2001/XMLSchema#";
pub const LDP: &str = "http://www.w3.org/ns/ldp#";
pub const ACL: &str = "http://www.w3.org/ns/auth/acl#";
pub const SECURITY: &str = "https://w3id.org/security#";
pub const MASTODON: &str = "http://joinmastodon.org/ns#";
/// Solid's own terms. `oidcIssuer` lives here, and it is the triple that makes
/// WebID-first login possible: an app handed a WebID dereferences it and reads
/// this to learn where to authenticate. Without it there is nothing to log in
/// to, however well the OIDC endpoints themselves work.
pub const SOLID: &str = "http://www.w3.org/ns/solid/terms#";
/// The personal-data-space vocabulary. `space:storage` is how a client
/// discovers the pod root rather than guessing at it.
pub const SPACE: &str = "http://www.w3.org/ns/pim/space#";

/// Ours. Structural markers for the faithful layer, and anything the standard
/// vocabularies genuinely lack.
pub const BROLLY: &str = "https://brolly.id/ns#";

/// Marks a node that stands for a JSON object, so an empty object survives a
/// round trip instead of vanishing into a subject with no triples.
pub const JSON_OBJECT: &str = "https://brolly.id/ns#JsonObject";
/// Stands for JSON `null`, which has no RDF literal equivalent.
pub const JSON_NULL: &str = "https://brolly.id/ns#null";
/// Records the lexicon a faithful-layer record came from.
pub const LEXICON: &str = "https://brolly.id/ns#lexicon";

pub const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
pub const RDF_FIRST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#first";
pub const RDF_REST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#rest";
pub const RDF_NIL: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#nil";

pub const XSD_STRING: &str = "http://www.w3.org/2001/XMLSchema#string";
pub const XSD_INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";
pub const XSD_DOUBLE: &str = "http://www.w3.org/2001/XMLSchema#double";
pub const XSD_BOOLEAN: &str = "http://www.w3.org/2001/XMLSchema#boolean";

/// Whether follows need approval. AS2's own term, and the one Mastodon reads
/// to render a lock on a profile — so it federates without translation.
pub const AS2_MANUALLY_APPROVES: &str =
    "https://www.w3.org/ns/activitystreams#manuallyApprovesFollowers";
/// An actor's header image (stage 4d, P8), beside `as:icon`.
pub const AS2_IMAGE: &str = "https://www.w3.org/ns/activitystreams#image";

/// Mastodon's own extensions, in their namespace rather than ours. Inventing
/// private terms for things the ecosystem already names is how a profile stops
/// round-tripping.
pub const MASTODON_DISCOVERABLE: &str = "http://joinmastodon.org/ns#discoverable";
pub const MASTODON_BOT: &str = "http://joinmastodon.org/ns#bot";

// --- canonical-layer predicates we actually map onto -----------------------
pub const FOAF_NAME: &str = "http://xmlns.com/foaf/0.1/name";
pub const FOAF_DEPICTION: &str = "http://xmlns.com/foaf/0.1/depiction";
pub const VCARD_NOTE: &str = "http://www.w3.org/2006/vcard/ns#note";

pub const FOAF_PERSON: &str = "http://xmlns.com/foaf/0.1/Person";
/// The *document* is not the person. `foaf:primaryTopic` is the link between
/// them, and keeping them distinct is why the WebID carries a `#me` fragment.
pub const FOAF_PERSONAL_PROFILE_DOCUMENT: &str =
    "http://xmlns.com/foaf/0.1/PersonalProfileDocument";
pub const FOAF_PRIMARY_TOPIC: &str = "http://xmlns.com/foaf/0.1/primaryTopic";
/// The profile's link to the member's ActivityPub actor (BR4): the WebID
/// half of the two-way link, answered by the actor's `webid`.
pub const FOAF_ACCOUNT: &str = "http://xmlns.com/foaf/0.1/account";
pub const SOLID_OIDC_ISSUER: &str = "http://www.w3.org/ns/solid/terms#oidcIssuer";
pub const SPACE_STORAGE: &str = "http://www.w3.org/ns/pim/space#storage";

// --- LDP resources and server-managed metadata (stage 5a) -------------------
//
// `store::resources` writes these into each pod's metadata graph, which it
// names and owns. They describe resources the server manages, so no client
// write can reach them there.

/// `r` exists. In the metadata graph this triple *is* existence.
pub const LDP_RESOURCE: &str = "http://www.w3.org/ns/ldp#Resource";
pub const LDP_CONTAINER: &str = "http://www.w3.org/ns/ldp#Container";
pub const LDP_BASIC_CONTAINER: &str = "http://www.w3.org/ns/ldp#BasicContainer";
pub const LDP_RDF_SOURCE: &str = "http://www.w3.org/ns/ldp#RDFSource";
pub const LDP_NON_RDF_SOURCE: &str = "http://www.w3.org/ns/ldp#NonRDFSource";
pub const LDP_CONTAINS: &str = "http://www.w3.org/ns/ldp#contains";
/// The class of a storage root. The same namespace as [`SPACE`]; Solid calls
/// it `pim:`.
pub const PIM_STORAGE: &str = "http://www.w3.org/ns/pim/space#Storage";

pub const DCTERMS: &str = "http://purl.org/dc/terms/";
pub const DCTERMS_MODIFIED: &str = "http://purl.org/dc/terms/modified";
pub const XSD_DATE_TIME: &str = "http://www.w3.org/2001/XMLSchema#dateTime";

/// An auxiliary resource (today only an `.acl`). Recorded, never contained.
pub const BROLLY_AUXILIARY: &str = "https://brolly.id/ns#Auxiliary";
/// A resource's version: a new ULID on every change, served as its `ETag`.
pub const BROLLY_VERSION: &str = "https://brolly.id/ns#version";
/// The pod's metadata layout version.
pub const BROLLY_LAYOUT: &str = "https://brolly.id/ns#layout";
/// Binary metadata (ADR 0013). No standard vocabulary names a
/// content-addressed blob; the digest is the join to the blob store.
pub const BROLLY_BLOB_DIGEST: &str = "https://brolly.id/ns#blobDigest";
pub const BROLLY_MEDIA_TYPE: &str = "https://brolly.id/ns#mediaType";
pub const BROLLY_BYTE_SIZE: &str = "https://brolly.id/ns#byteSize";

/// An upload's alt text, in its `.meta` (Mastodon's description).
pub const BROLLY_ALT_TEXT: &str = "https://brolly.id/ns#altText";
/// A protocol upload's mark, in its `.meta` (stage 4d, P3): which protocol
/// uploaded it, and when.
pub const BROLLY_UPLOADED_VIA: &str = "https://brolly.id/ns#uploadedVia";
pub const BROLLY_UPLOADED_AT: &str = "https://brolly.id/ns#uploadedAt";
pub const BROLLY_VIA_ATPROTO: &str = "https://brolly.id/ns#ATProto";
pub const BROLLY_VIA_MASTODON: &str = "https://brolly.id/ns#Mastodon";

// --- Mastodon Tier 1's member documents (spec 2026-12-17, T11, T13) --------

pub const DCTERMS_CREATED: &str = "http://purl.org/dc/terms/created";
/// The class `/~/settings/moderation.ttl` is registered under.
pub const BROLLY_MODERATION_SETTINGS: &str = "https://brolly.id/ns#ModerationSettings";
/// The class `/~/settings/mastodon.ttl` is registered under.
pub const BROLLY_MASTODON_SETTINGS: &str = "https://brolly.id/ns#MastodonSettings";
pub const BROLLY_BLOCK: &str = "https://brolly.id/ns#Block";
pub const BROLLY_MUTE: &str = "https://brolly.id/ns#Mute";
pub const BROLLY_DOMAIN_BLOCK: &str = "https://brolly.id/ns#DomainBlock";
pub const BROLLY_PIN: &str = "https://brolly.id/ns#Pin";
pub const BROLLY_AGENT: &str = "https://brolly.id/ns#agent";
pub const BROLLY_DOMAIN: &str = "https://brolly.id/ns#domain";
pub const BROLLY_EXPIRES_AT: &str = "https://brolly.id/ns#expiresAt";
pub const BROLLY_HIDE_NOTIFICATIONS: &str = "https://brolly.id/ns#hideNotifications";
pub const BROLLY_STATUS: &str = "https://brolly.id/ns#status";
pub const BROLLY_TIMELINE: &str = "https://brolly.id/ns#timeline";
pub const BROLLY_LAST_READ_ID: &str = "https://brolly.id/ns#lastReadId";
pub const BROLLY_READ_THROUGH: &str = "https://brolly.id/ns#readThrough";
pub const BROLLY_HIDDEN_THROUGH: &str = "https://brolly.id/ns#hiddenThrough";
pub const BROLLY_CLEARED_BEFORE: &str = "https://brolly.id/ns#clearedBefore";
pub const BROLLY_DISMISSED: &str = "https://brolly.id/ns#dismissed";
pub const BROLLY_DEFAULT_VISIBILITY: &str = "https://brolly.id/ns#defaultVisibility";
pub const BROLLY_DEFAULT_SENSITIVE: &str = "https://brolly.id/ns#defaultSensitive";
pub const BROLLY_DEFAULT_LANGUAGE: &str = "https://brolly.id/ns#defaultLanguage";
/// The directory opt-in (spec T10, D10), on the WebID in the profile
/// document: written only by an explicit choice.
pub const BROLLY_LISTED_IN_DIRECTORY: &str = "https://brolly.id/ns#listedInDirectory";

// --- Mastodon Tiers 2–3's member documents (spec 2026-12-18, S3) ----------

pub const BROLLY_BOOKMARK: &str = "https://brolly.id/ns#Bookmark";
pub const BROLLY_MASTODON_LISTS: &str = "https://brolly.id/ns#MastodonLists";
pub const BROLLY_MASTODON_LIST: &str = "https://brolly.id/ns#MastodonList";
pub const BROLLY_MASTODON_FILTERS: &str = "https://brolly.id/ns#MastodonFilters";
pub const BROLLY_MASTODON_FILTER: &str = "https://brolly.id/ns#MastodonFilter";
pub const BROLLY_FILTER_KEYWORD: &str = "https://brolly.id/ns#FilterKeyword";
pub const BROLLY_FILTER_STATUS: &str = "https://brolly.id/ns#FilterStatus";
pub const BROLLY_FEATURED_ON_PROFILE: &str = "https://brolly.id/ns#FeaturedOnProfile";
pub const BROLLY_FEATURED_TAG: &str = "https://brolly.id/ns#FeaturedTag";
pub const BROLLY_ENDORSEMENT: &str = "https://brolly.id/ns#Endorsement";
pub const BROLLY_FOLLOWED_TAG: &str = "https://brolly.id/ns#FollowedTag";
pub const BROLLY_ACCOUNT_NOTE: &str = "https://brolly.id/ns#AccountNote";
pub const BROLLY_THREAD_MUTE: &str = "https://brolly.id/ns#ThreadMute";
pub const BROLLY_POLL_VOTE: &str = "https://brolly.id/ns#PollVote";
pub const BROLLY_EDIT_HISTORY: &str = "https://brolly.id/ns#EditHistory";
pub const BROLLY_EDIT_VERSION: &str = "https://brolly.id/ns#EditVersion";
pub const BROLLY_SCHEDULED_STATUS: &str = "https://brolly.id/ns#ScheduledStatus";
pub const BROLLY_MEMBER: &str = "https://brolly.id/ns#member";
pub const BROLLY_REPLIES_POLICY: &str = "https://brolly.id/ns#repliesPolicy";
pub const BROLLY_EXCLUSIVE: &str = "https://brolly.id/ns#exclusive";
pub const BROLLY_CONTEXT: &str = "https://brolly.id/ns#context";
pub const BROLLY_ACTION: &str = "https://brolly.id/ns#action";
pub const BROLLY_KEYWORD: &str = "https://brolly.id/ns#keyword";
pub const BROLLY_WHOLE_WORD: &str = "https://brolly.id/ns#wholeWord";
pub const BROLLY_COMMENT: &str = "https://brolly.id/ns#comment";
pub const BROLLY_CHOICE: &str = "https://brolly.id/ns#choice";
pub const BROLLY_POLL_STARTED_AT: &str = "https://brolly.id/ns#pollStartedAt";
pub const BROLLY_HIDE_TOTALS: &str = "https://brolly.id/ns#hideTotals";
pub const BROLLY_SHOW_REBLOGS: &str = "https://brolly.id/ns#showReblogs";
pub const BROLLY_NOTIFY: &str = "https://brolly.id/ns#notify";
pub const BROLLY_LANGUAGE: &str = "https://brolly.id/ns#language";
pub const BROLLY_SCHEDULED_AT: &str = "https://brolly.id/ns#scheduledAt";
pub const BROLLY_PARAMS: &str = "https://brolly.id/ns#params";
pub const BROLLY_ATTACHMENT: &str = "https://brolly.id/ns#attachment";
pub const BROLLY_FILTER: &str = "https://brolly.id/ns#filter";
pub const BROLLY_TAG: &str = "https://brolly.id/ns#tag";
pub const BROLLY_SOURCE_TEXT: &str = "https://brolly.id/ns#sourceText";
pub const BROLLY_QUESTION: &str = "https://brolly.id/ns#question";
pub const BROLLY_POLL_OPTIONS: &str = "https://brolly.id/ns#pollOptions";
pub const DCTERMS_TITLE: &str = "http://purl.org/dc/terms/title";

// --- contained resource metadata (stage 5b, H13) ---------------------------

/// POSIX file metadata, which Solid Protocol §4.2.1 uses to describe a
/// container's members. Neither term declares a range, so both are written as
/// `xsd:integer` by our choice.
pub const STAT: &str = "http://www.w3.org/ns/posix/stat#";
/// A member's modified time in seconds since the epoch: the same instant as
/// its `dcterms:modified`, in the second form §4.2.1 names.
pub const STAT_MTIME: &str = "http://www.w3.org/ns/posix/stat#mtime";
/// A binary member's length in bytes. Not served for an RDF source, whose
/// serialized length depends on the syntax the client asked for.
pub const STAT_SIZE: &str = "http://www.w3.org/ns/posix/stat#size";

// --- discovery (stage 5b, H6 and H8; 5d, H3) -------------------------------
//
// The link relations a pod read advertises. The LDP classes above are the
// `rel="type"` *values*; the Solid ones are relation IRIs, which is what
// `rel=` carries when no short name is registered. `describedby` and
// `describes` are the exception: IANA-registered short names (RFC 6892),
// carried verbatim.

/// `Link rel="…#owner"` on the storage root, and the predicate the storage
/// description uses for the same statement. Solid Protocol §4.1.
pub const SOLID_OWNER: &str = "http://www.w3.org/ns/solid/terms#owner";
/// `Link rel="…#storageDescription"` on every resource in a storage
/// (Solid Protocol §4.1). Points at the generated document
/// `brolly_solid::storage_description` serves.
pub const SOLID_STORAGE_DESCRIPTION: &str = "http://www.w3.org/ns/solid/terms#storageDescription";
/// `Link rel="describedby"` on every non-auxiliary resource: where its
/// description lives, the `.meta` auxiliary (Solid Protocol §4.3). Always
/// sent, exists or not — the same contract as `rel="acl"`.
pub const DESCRIBEDBY: &str = "describedby";
/// `Link rel="describes"` on a `.meta`: the resource it describes (RFC 6892).
/// The inverse direction, so a client landing on a description knows what it
/// is looking at.
pub const DESCRIBES: &str = "describes";

// --- type indexes and the preferences file (spec 6, H2) ---------------------
//
// SolidOS reads these off every profile it is handed: without the pointers it
// cannot find the type indexes or the preferences file, and without the
// indexes themselves it cannot discover anything else. The terms come from the
// Solid Type Indexes spec and the workspace ontology (pim/space); each IRI is
// pinned byte-for-byte by test below, so a typo is a red build rather than a
// silently broken workspace on every member's pod.

/// The class of both type index documents (the Solid Type Indexes spec).
pub const SOLID_TYPE_INDEX: &str = "http://www.w3.org/ns/solid/terms#TypeIndex";
/// The public type index's other class: its registrations are publicly
/// discoverable (the Solid Type Indexes spec).
pub const SOLID_LISTED_DOCUMENT: &str = "http://www.w3.org/ns/solid/terms#ListedDocument";
/// The private type index's other class: its registrations are not (the Solid
/// Type Indexes spec).
pub const SOLID_UNLISTED_DOCUMENT: &str = "http://www.w3.org/ns/solid/terms#UnlistedDocument";
/// Points from the profile at the public type index.
pub const SOLID_PUBLIC_TYPE_INDEX: &str = "http://www.w3.org/ns/solid/terms#publicTypeIndex";
/// Points from the profile at the private type index.
pub const SOLID_PRIVATE_TYPE_INDEX: &str = "http://www.w3.org/ns/solid/terms#privateTypeIndex";
/// One entry in a type index: "documents of this class live here" (the Solid
/// Type Indexes spec). What a Solid app reads to find a member's data.
pub const SOLID_TYPE_REGISTRATION: &str = "http://www.w3.org/ns/solid/terms#TypeRegistration";
/// A registration's class: what kind of thing is registered.
pub const SOLID_FOR_CLASS: &str = "http://www.w3.org/ns/solid/terms#forClass";
/// A registration's document: where the one instance lives.
pub const SOLID_INSTANCE: &str = "http://www.w3.org/ns/solid/terms#instance";
/// The preferences file's class. The workspace ontology names it
/// `ConfigurationFile`, and no source spec defines a `PreferencesFile` — the
/// solid terms and the workspace ontology were checked, and both NSS's
/// template and SolidOS's own `preferencesFileDocument` assert this one.
pub const SPACE_CONFIGURATION_FILE: &str = "http://www.w3.org/ns/pim/space#ConfigurationFile";
/// Points from the profile at the preferences file.
pub const SPACE_PREFERENCES_FILE: &str = "http://www.w3.org/ns/pim/space#preferencesFile";
/// Everyone. `acl:agentClass foaf:Agent` is the one WAC grant that reaches
/// anonymous callers, which is why the public type index's world grant goes
/// through it — and why it appears nowhere else in provisioning.
pub const FOAF_AGENT: &str = "http://xmlns.com/foaf/0.1/Agent";

// --- Client ID Documents (spec 6, H3) ----------------------------------------
//
// The terms a Solid-OIDC Client ID Document is read with. The Solid-OIDC
// spec (§5.1) defines them only through its normative JSON-LD context,
// `https://www.w3.org/ns/solid/oidc-context.jsonld`, which maps
// `redirect_uris` and `client_name` onto this vocabulary. The namespace is
// **http**, not https — the spec's own note calls that out — and each IRI is
// pinned byte-for-byte by test below, so a typo is a red build rather than
// every Client ID Document silently failing to be one.

/// The Solid-OIDC client vocabulary. **http**, not https: the spec's note in
/// §5.1.1 says the vocabulary uses the http scheme even though the context
/// document itself must be fetched over https.
pub const SOLID_OIDC: &str = "http://www.w3.org/ns/solid/oidc#";
/// The redirect URIs a Client ID Document lists for its client. The JSON-LD
/// context gives it an `@id`/`@set` container, so each listed URI is a direct
/// object of this predicate on the client's own IRI — not an RDF collection.
pub const SOLID_OIDC_REDIRECT_URIS: &str = "http://www.w3.org/ns/solid/oidc#redirect_uris";
/// The client's name, which the consent screen shows in place of the raw IRI
/// (spec 6, H3) — the same part of the screen a registered client's
/// `client_name` fills.
pub const SOLID_OIDC_CLIENT_NAME: &str = "http://www.w3.org/ns/solid/oidc#client_name";

#[cfg(test)]
mod tests {
    use super::*;

    /// These two IRIs are what a `Link` header's `rel=` carries **verbatim**
    /// — Solid has no registered short name for either — so a typo is a link
    /// relation no client recognises, not a compile error. `describedby` and
    /// `describes` are registered short names (RFC 6892), so a typo there is
    /// the same class of failure.
    #[test]
    fn the_discovery_relations_are_solid_terms() {
        for term in [SOLID_OWNER, SOLID_STORAGE_DESCRIPTION] {
            assert!(term.starts_with(SOLID), "{term}");
        }
        assert_eq!(SOLID_OWNER, "http://www.w3.org/ns/solid/terms#owner");
        assert_eq!(
            SOLID_STORAGE_DESCRIPTION,
            "http://www.w3.org/ns/solid/terms#storageDescription"
        );
        assert_eq!(DESCRIBEDBY, "describedby");
        assert_eq!(DESCRIBES, "describes");
    }

    #[test]
    fn resource_terms_live_in_their_namespaces() {
        for term in [
            LDP_RESOURCE,
            LDP_CONTAINER,
            LDP_BASIC_CONTAINER,
            LDP_RDF_SOURCE,
            LDP_NON_RDF_SOURCE,
            LDP_CONTAINS,
        ] {
            assert!(term.starts_with(LDP), "{term}");
        }
        assert!(PIM_STORAGE.starts_with(SPACE));
        assert!(DCTERMS_MODIFIED.starts_with(DCTERMS));
        assert!(XSD_DATE_TIME.starts_with(XSD));
        for term in [
            BROLLY_AUXILIARY,
            BROLLY_VERSION,
            BROLLY_LAYOUT,
            BROLLY_BLOB_DIGEST,
            BROLLY_MEDIA_TYPE,
            BROLLY_BYTE_SIZE,
            BROLLY_ALT_TEXT,
            BROLLY_UPLOADED_VIA,
            BROLLY_UPLOADED_AT,
            BROLLY_VIA_ATPROTO,
            BROLLY_VIA_MASTODON,
        ] {
            assert!(term.starts_with(BROLLY), "{term}");
        }
        // The Solid Protocol's prefix table writes `stat:` without the `#`,
        // but the vocabulary's terms carry it: `statsize` is not a term.
        assert_eq!(STAT, "http://www.w3.org/ns/posix/stat#");
        for term in [STAT_MTIME, STAT_SIZE] {
            assert!(term.starts_with(STAT), "{term}");
        }
    }

    #[test]
    fn the_blob_terms_keep_the_iris_already_stored() {
        // ADR 0013 pods already hold triples with these IRIs; the upgrade reads
        // them back, so moving the constants must not rename them.
        assert_eq!(BROLLY_BLOB_DIGEST, "https://brolly.id/ns#blobDigest");
        assert_eq!(BROLLY_MEDIA_TYPE, "https://brolly.id/ns#mediaType");
        assert_eq!(BROLLY_BYTE_SIZE, "https://brolly.id/ns#byteSize");
    }

    /// Spec 6, H2: these IRIs are written into every member's pod and served on
    /// every profile, and no client negotiates to discover a typo — a wrong
    /// byte is a silently broken workspace. Pinned byte-for-byte, each against
    /// its source: the `solid:` terms against the Solid Type Indexes spec and
    /// the solid terms vocabulary, the `space:` and `foaf:` ones against the
    /// workspace ontology and WAC's agent classes.
    #[test]
    fn the_type_index_and_preferences_terms_are_pinned() {
        assert_eq!(
            SOLID_TYPE_INDEX,
            "http://www.w3.org/ns/solid/terms#TypeIndex"
        );
        assert_eq!(
            SOLID_LISTED_DOCUMENT,
            "http://www.w3.org/ns/solid/terms#ListedDocument"
        );
        assert_eq!(
            SOLID_UNLISTED_DOCUMENT,
            "http://www.w3.org/ns/solid/terms#UnlistedDocument"
        );
        assert_eq!(
            SOLID_PUBLIC_TYPE_INDEX,
            "http://www.w3.org/ns/solid/terms#publicTypeIndex"
        );
        assert_eq!(
            SOLID_PRIVATE_TYPE_INDEX,
            "http://www.w3.org/ns/solid/terms#privateTypeIndex"
        );
        assert_eq!(
            SOLID_TYPE_REGISTRATION,
            "http://www.w3.org/ns/solid/terms#TypeRegistration"
        );
        assert_eq!(SOLID_FOR_CLASS, "http://www.w3.org/ns/solid/terms#forClass");
        assert_eq!(SOLID_INSTANCE, "http://www.w3.org/ns/solid/terms#instance");
        // The preferences file's class. The spec's table says
        // `pim:PreferencesFile`, but the workspace ontology defines no such
        // term — `ConfigurationFile` is the one it defines, and the one NSS's
        // template and SolidOS's own writer both assert, so that is what a pod
        // must hold for SolidOS to recognise the file.
        assert_eq!(
            SPACE_CONFIGURATION_FILE,
            "http://www.w3.org/ns/pim/space#ConfigurationFile"
        );
        assert_eq!(
            SPACE_PREFERENCES_FILE,
            "http://www.w3.org/ns/pim/space#preferencesFile"
        );
        assert_eq!(FOAF_AGENT, "http://xmlns.com/foaf/0.1/Agent");
    }

    /// Spec 6, H3: these IRIs are what a fetched Client ID Document is read
    /// with, and no client negotiates to discover a typo — a wrong byte is
    /// every Solid app failing to log in. Pinned byte-for-byte against the
    /// Solid-OIDC spec's normative JSON-LD context (its Appendix A), which is
    /// the only place the vocabulary is defined. Note the **http** scheme:
    /// the spec's §5.1.1 note says the vocabulary uses http even though the
    /// context document itself is fetched over https — writing https here
    /// would refuse every conforming document.
    #[test]
    fn the_client_id_document_terms_are_pinned() {
        assert_eq!(SOLID_OIDC, "http://www.w3.org/ns/solid/oidc#");
        assert_eq!(
            SOLID_OIDC_REDIRECT_URIS,
            "http://www.w3.org/ns/solid/oidc#redirect_uris"
        );
        assert_eq!(
            SOLID_OIDC_CLIENT_NAME,
            "http://www.w3.org/ns/solid/oidc#client_name"
        );
        for term in [SOLID_OIDC_REDIRECT_URIS, SOLID_OIDC_CLIENT_NAME] {
            assert!(term.starts_with(SOLID_OIDC), "{term}");
        }
    }
}
