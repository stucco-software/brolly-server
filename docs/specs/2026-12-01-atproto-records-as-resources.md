# Stage 4b: records are Solid resources

**Status:** Drafted 2026-12-01; design agreed with the operator the same
day; revised twice after adversarial reviews against the tree, which added
H0 (field names escaped), H6 (one write at a time per member) and H7
(resync), and settled negotiation, ETags and the quota. Implemented
2026-12-08: H5, H0, H6, H8, H1–H3, H7, H4, in that order
(`docs/plans/2026-12-01-atproto-records-as-resources.md`). Chunk 1's H6
landed inside the operator's merge commit dc5167a ("mastodon!"), completed
by f46c2d4 (the social-graph harness gets `member_locks`). Review fixes
after chunks 1–2: `nsid::unescape_field` refuses non-canonical escapes
(lowercase hex, an escaped byte that is kept as itself) and
`faithful::decode` fails when two predicates decode to one key; a
write's commit, announcement and pod copy run in one task holding the
member's lock, so a client disconnect cannot drop the copy of a write that
committed (the first fix spawned only the announcement and the copy, which
left the commit itself in the cancellable handler — corrected in the final
review); a task that fails after the commit still answers the commit, and
one that fails before the commit is known answers 500 saying the write may
have landed and to check with getRecord; a runtime shutdown still cancels
the task silently, and resync repairs the pod (not the firehose);
`within_quota`'s directory walk, and the account and admin pages' usage
figures, run on the blocking pool; `getPreferences` answers 500 rather than
`[]` when the preferences document holds preferences that no longer decode;
resync reports an unreadable record or listing and goes on; a collection's
ACL is created only when neither the container nor its `.acl` exists (a
member's ACL put first is kept, per Decision E); a delete's pod half goes
through `ingest::remove_resource`, which refuses anything not a direct,
non-auxiliary member of a collection container. Decision C supersedes ADR
0022's "one-time upgrade on pod open". The member-facing statement is the
Developers page's Records row; the front end's docs (brolly.id) are a
follow-up. Next Solid hardening: listing bounds, and a cached usage figure
for `within_quota`. Follow-ups: (a) RDF/XML output is malformed for a
predicate whose fragment has no valid XML local-name ending — H0's
escaping makes non-ASCII keys such as `ключ` hit it (keys `""` and `"123"`
already did); (b) H0 changes how a stored raw key containing `%` decodes —
Decision C covers development pods; an AS2 note written before H0 with a
raw `%XX` key that is now a non-canonical escape fails to decode and drops
out of timelines (development data, under Decision C). Divergences from the plan: resync
removes through `ingest::remove_resource` rather than a bare `remove`; the
Records row also says that what a Solid app creates in a collection folder
inherits its public read, and that a document named like a collection can
sit beside the folder.
**Roadmap:** `docs/specs/2026-09-17-interop-roadmap.md`, stage 4's ATProto
half, part b (of a–e).
**Depends on:** ADR 0022 (the pod is the core; the repo is a projection of
it), stage 4a (`docs/specs/2026-11-26-atproto-data-model-and-lexicons.md` —
every record reaching the pod has passed the gate and is the committed
value), stage 5a (`docs/specs/2026-09-22-solid-resource-metadata.md` —
resources, containment, metadata, ETags), ADR 0012 (ActivityPub notes as
resources under `/~/notes/`, the precedent).

## Problem

A record written over XRPC lands in the signed repo and then, best effort,
in a named graph `at://{did}/{collection}/{rkey}`. That graph is outside the
storage root (`https://{member}.{base}/~/`), so it is "protocol state": in
the export, but not an LDP resource. No Solid app can GET a member's posts,
no container lists them, and no ACL governs them. Deleting a record leaves
its graph behind. ADR 0022 says the record *is* the resource
`/~/{collection}/{rkey}`; today it is not.

## Goals

1. Every record the repo holds is the resource
   `https://{member}.{base}/~/{collection}/{rkey}` — `at://{did}/{c}/{r}`
   maps to it by the identity function on `{c}/{r}`.
2. A collection is an LDP container listing its records, publicly readable
   by default, governed by WAC like any container.
3. A record resource answers GET as RDF (faithful Turtle, as every resource
   does) or as its original JSON.
4. Deleting a record deletes its resource, and the pod copy ends a write in
   the state the repo is in — never a stale one.

## Non-goals

- **The write path stays repo-first** until part c: the pod write follows
  the commit. Part c inverts it and makes a failed pod write fail the write.
- **Solid writes into a collection are allowed and do not reach the repo**
  (Decision A). A record created, changed or deleted over Solid is not
  signed, not announced, and not seen by the network; the next XRPC write to
  that rkey overwrites the pod copy, and H7's resync puts it back. A Solid
  edit that gives a field two values decodes to one of them. The member
  docs say all of this.
- **No migration** (Decision C). Existing `at://` graphs are left where they
  are; nothing reads them any more. Development pods are reset or resynced
  (H7), not upgraded.
- **The write side of the JSON form.** `application/json` is not
  parseable RDF; a Solid client that GETs the JSON and PUTs it back stores
  a binary, as today.
- **Discovery.** Records are not registered in the type index; Solid apps
  find them by listing `/~/` (owner) or a collection container. A later part
  may register collections.
- **Listing bounds.** A public collection container lists every member, and
  pod reads are not rate-limited. This is the existing open item "listing
  bounds" (Solid production push), now reachable unauthenticated on large
  collections such as `app.bsky.feed.like`. Accepted for this part and named
  as the next Solid hardening item.
- Blobs (part d), the profile both ways (part e; the canonical triples are
  unchanged here), container constraints and validated Solid writes (part c).

## Design

### H0. Field names are escaped into predicates

Faithful predicates are `at://{nsid}#{field}` (`domain/src/nsid.rs`), built
unchecked from the raw key. A key holding a space, `<`, `>`, `"`, `{`, `}`,
`|`, `\`, `^`, `` ` ``, a newline or a second `#` makes a predicate that is
not an IRI: the Turtle and N-Quads writers emit it verbatim, so the served
document fails to parse — or, with a crafted key, parses into triples the
member never wrote, on the member's origin, unauthenticated once H3 makes
the collection public. The data model puts no limit on key text, and must
not (the ATProto data model allows any string key).

`nsid::predicate` leaves unescaped only the ASCII `ipchar` set — ASCII
letters and digits, `-._~`, the `sub-delims` `!$&'()*+,;=`, `:` and `@` —
and percent-encodes everything else as UTF-8: every non-ASCII character
(so no `ucschar` range has to be got exactly right — U+0085, private-use
and noncharacter code points are rejected by the IRI parser even where
`é` is not), every other ASCII character, and `%` itself. `nsid::split`
decodes; a malformed escape (a `%` not followed by two hex digits, or
bytes that are not UTF-8 — only reachable by a Solid edit) is refused, so
`decode` fails and H4 falls back to RDF. Keys made only of the unescaped
set — `text`, `$type`, `createdAt`, `@context` — are unchanged, so
existing graphs keep reading. The NSID part needs no escaping (its
grammar is ASCII letters, digits, `-` and `.`).

The property test in `domain/tests/roundtrip.rs` draws keys from arbitrary
strings and round-trips through `syntax::serialize` → `syntax::parse` as
Turtle and as N-Quads, not only in memory; a unit test pins U+0085,
U+E000, U+FDD0, U+FFFE, a newline, `#`, `%` and `>`, which a property
test will not reliably draw.

### H1. The record is the resource

`ingest` becomes:

```rust
pub fn ingest(
    w: &mut PodWrite<'_>,
    record: &Value,        // data_model::to_json of the committed IPLD (4a, H1)
    resource: &str,        // {root}{collection}/{rkey}
    webid: &str,
    profile_document: &str,
) -> Result<usize, IngestError>
```

It writes the faithful encoding with the resource as subject and graph
(`faithful::resource_nodes`) through `PodWrite::put(resource,
Content::Rdf(…))`, and the canonical quads, unchanged, into the profile
document graph (outside the root) with `insert`, in the same `PodWrite`.

- `put` replaces the content, records kind, modified time and version, and
  creates `{root}{collection}/` and its containment if missing — as
  ActivityPub's `inbox::write_record` does for `/~/notes/`.
- `ingest::resource_iri(root, collection, rkey)` names the resource;
  `ingest::at_uri` keeps meaning the wire's AT-URI. Nothing builds a graph
  named `at://…` any more.
- An update or put of an existing rkey replaces the resource (new version,
  new ETag); a `.acl`/`.meta` the member made for it is untouched.
- `ingest_written` dispatches on `op.action`: create/update → `ingest`,
  delete → H2. Its doc comment and the "a delete leaves the pod copy alone"
  comment go. One `pod.write` per op, as today.

### H2. Delete deletes

A delete op (`deleteRecord`, `applyWrites#delete`) removes the resource
with `PodWrite::remove`, which also removes its own `.acl`/`.meta` and its
containment triple. `remove` on a resource that is not there returns
`Ok(false)`: a record whose resource a member already deleted over Solid is
deleted from the repo without error. The collection container stays when it
empties. Canonical profile triples are not retracted (part e).

### H3. The collection's ACL

Inside the same `pod.write`, before the `put`, `ingest` checks
`w.meta(&container)?.is_none()`. If the container does not exist yet, the
write also puts `{root}{collection}/.acl` (`Content::Auxiliary`):

```turtle
@prefix acl: <http://www.w3.org/ns/auth/acl#> .
@prefix foaf: <http://xmlns.com/foaf/0.1/> .

<#owner> a acl:Authorization ;
    acl:agent <{webid}> ;
    acl:accessTo <./> ; acl:default <./> ;
    acl:mode acl:Read, acl:Write, acl:Control .

<#public> a acl:Authorization ;
    acl:agentClass foaf:Agent ;
    acl:accessTo <./> ; acl:default <./> ;
    acl:mode acl:Read .
```

(Absolute IRIs in the stored quads.) WAC's closest ACL governs alone
(`authz/src/wac.rs`), so the owner grant must be in it; `acl:default`
carries both to every record.

- An existing container keeps whatever ACL it has, or none (inheriting the
  root's private default). brolly never rewrites an ACL (Decision E); a
  member's edit to the ACL brolly created survives later writes.
- A member who empties and deletes a collection container deletes its
  `.acl` with it; the next XRPC write into that collection creates both
  again, public. The member docs say so.
- The storage root `/~/` stays private: only collections holding records
  are public, and listing `/~/` still needs the owner.
- Tightening a collection's ACL governs Solid reads only; the repo,
  `getRecord`, `listRecords`, CAR export and the firehose carry every record
  regardless (ADR 0022, "Read ACLs cannot unpublish").
- A takendown member's pod already answers 404 (`server/src/pod.rs`), public
  collections included.

### H4. The JSON form — a core rule, not an ATProto one

A resource whose content is a faithful encoding — its graph has
`<resource> brolly:lexicon ?l` and `faithful::decode` accepts it — answers
JSON with `faithful::decode` of its own graph: the JSON it was written
from. The rule lives in the Solid read path and names no protocol.

- **Negotiation** is a new function in `adapters/solid`, used only by the
  LDP read path, returning `Rdf(WriteFormat) | Json`. Every caller of
  `ldp::read` gets the rule, so the internal API's file read
  (`GET /internal/v1/accounts/{username}/files/{*path}`, a service reading
  on a member's behalf) also answers a faithful resource's JSON when its
  `Accept` strictly prefers it. Kept deliberately: it is the same read.
  `domain::syntax::negotiate` and its other callers (the profile, the
  storage description) are unchanged. JSON is chosen only when
  `application/json` is in `Accept` with a `q` **strictly greater** than the
  best RDF match, `*/*` counting as an RDF match for Turtle. So
  `application/json` alone → JSON; `application/json, text/plain, */*`
  (axios's default) → Turtle, as today; `application/json;q=0.5,
  text/turtle` → Turtle.
- **No JSON form → today's answer.** A resource that is not a faithful
  encoding (a member's hand-written Turtle, a container, an auxiliary)
  answers what `negotiate` answers today — Turtle for `application/json`
  alone. No 406; no client sees a change except on faithful resources.
  Binaries are unchanged.
- **ETag.** A JSON answer carries `"{version}.json"`; `json` joins
  `conditional.rs`'s `TOKENS`, so `If-None-Match` compares whole tags (a
  cached Turtle tag never revalidates JSON) and `If-Match` the version.
- Same WAC, `Vary: Accept`, `Last-Modified` and `Content-Type:
  application/json`; HEAD agrees with GET.
- **Fidelity is a requirement:** for every record written over XRPC, GET
  JSON equals `getRecord`'s `value`, and GET Turtle → parse → decode equals
  it too. A record the faithful layer cannot round-trip is a bug fixed here.
- ActivityPub notes get their AS2 JSON under `application/json` too. AS2
  fetchers ask for `application/activity+json`, which this part does not
  change.

### H5. Rkeys that would name an auxiliary

An rkey ending in `.acl` or `.meta` would map onto a path the core treats as
an auxiliary resource (`store/src/resources.rs`, `check_kind`). `parse_rkey`
(`adapters/atproto/src/repo.rs`), which every `PlannedWrite` constructor
goes through — so `createRecord`, `putRecord` (with or without
`swapRecord`), `swapCommit` and every `applyWrites` op alike — refuses them as `RepoError::InvalidRecord`: `record key
{rkey} is not allowed: it would name a Solid auxiliary resource` (400
`InvalidRequest`), before any repo work. Minted TIDs never end that way. Reads
(`record_path`, used by `getRecord`) are unchanged: `getRecord foo.acl`
stays `RecordNotFound`, since no such record can exist.
This joins the 4a spec's list of deliberate strictness beyond the reference.

No other rkey or NSID needs a rule. The rkey grammar
(`[A-Za-z0-9._:~-]`, not `.` or `..`) has no `/`; NSIDs have no `/` and
need dotted segments, so no collection can be `notes`, `settings` or any
existing top-level name, and `com.example.meta` is the ordinary container
`/~/com.example.meta/`. Tests pin `:` and `~` in an rkey, fetched raw and
percent-encoded.

### H6. One write at a time per member, pod included

The pod write runs after the commit, outside the repo's compare-and-swap.
Two writes from one member can therefore reach the pod out of order: a
create committed at rev 1 and a delete at rev 2, whose `remove` runs first
and whose `put` runs second, leave a deleted post public with nothing to
repair it.

`commit_write` — the only caller of `perform_write`, and so of every
repo-and-pod write — holds a per-member async mutex (a
`std::sync::Mutex<HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>` in
`AppState`, entries created on demand) from before `perform_write` through
`ingest_written`. RocksDB lets one process open a pod, so in-process is
enough. Writes for one member are serial end to end; members do not wait on
each other. The compare-and-swap inside stays; with the mutex it guards
`swapCommit`'s and `swapRecord`'s head and record checks. A pod write that
fails is still logged, not fatal, until part c — and H7 repairs it.

### H7. Resync: the pod from the repo

`brolly-admin atproto resync <member>` (and `--all`) rebuilds a member's
record resources from their repo. Like the other pod verbs
(`blob-sweep`), it runs against a **stopped server** — the store refuses a
second process — so repairing a logged pod-write failure needs a stop; that
is acceptable for a repair, and part c removes the failure mode. A resync of
a takendown member is refused.

1. For each record in the repo tree: compute its resource (H1). If the
   resource's graph already decodes (`faithful::decode`) to the record,
   skip it — no new version, no ETag change. Otherwise write it through a
   `resync` entry point that does H1's `put` and H3's ACL rule but **not**
   the canonical layer: re-asserting `app.bsky.actor.profile/self` onto the
   WebID would add a second `foaf:name` beside one the member has since
   changed over Solid or ActivityPub (part e owns that).
2. Remove a resource only when **all** hold: it is a direct, non-container
   member of `/~/{nsid}/` where `{nsid}` is a valid NSID; its graph carries
   `<resource> brolly:lexicon "{nsid}"` — the faithful marker for that same
   collection, which only a record write puts there; and the repo has no
   record `{nsid}/{rkey}`. Never descend into a subcontainer, never touch a
   resource without that marker. Reverse-DNS folder names are valid NSIDs,
   and Solid apps use them (`/~/com.example.notes/`); a member's own files
   there survive.

Idempotent: a second run writes nothing.

### H8. Quota

Record writes are pod writes and count against the member's quota, as
`putPreferences` already does. `createRecord`, `putRecord` (with or without
`swapRecord`), `swapCommit`, and `applyWrites` when it holds any non-delete
op, check `within_quota` with the request body's size before the commit and
answer the same 400 `InvalidRequest` "the pod is at its quota" as
`putPreferences`. Deletes are never refused for quota. `within_quota` walks
the pod directory on every check — on the blocking pool, not an async
worker, since the stage 4b review — so that cost now lands on every like.
It is accepted here and named beside listing bounds as a follow-up (a
cached usage figure).

## Data flow (after this part)

```
XRPC write ─► gate (4a, H5) ─► quota (H8) ─► [member mutex (H6)
              repo commit ─► firehose
              pod.write per op:
                create/update: put /~/{c}/{r}; if /~/{c}/ was new, put /~/{c}/.acl;
                               insert canonical → profile document
                delete:        remove /~/{c}/{r}                        ]
Solid GET /~/{c}/{r}  ─► WAC ─► Turtle … or JSON (H4)
Solid GET /~/{c}/     ─► WAC ─► container listing
brolly-admin atproto resync ─► pod rebuilt from the repo (H7)
```

## Testing

**Moved (they read or write the `at://` graph today), none weakened:**
- `adapters/atproto/src/ingest.rs`: the seven tests that read graphs, on a
  fixture that provisions a storage root (`put` needs one). The two that do
  not read graphs (`the_predicates_carry_their_own_lexicon`,
  `an_at_uri_names_the_did_not_the_handle`) stay as they are.
- `server/tests/xrpc.rs`: `a_write_lands_in_both_the_repo_and_the_pod`,
  `an_unmapped_lexicon_writes_through_xrpc_too`,
  `a_record_without_a_type_is_given_its_collection`,
  `the_pod_copy_is_what_was_committed_not_the_request`.
- `server/tests/harmonization.rs`:
  `an_atproto_profile_write_is_visible_to_activitypub`,
  `an_unmapped_lexicon_does_not_touch_the_shared_profile` (both call
  `ingest` directly; they change with its signature, in the same commit).

**New:**
- H0: keys with each problem character (including U+0085, U+E000, U+FDD0,
  U+FFFE), and the crafted injection key,
  round-trip through Turtle and N-Quads; the served Turtle of such a record
  parses to exactly its own triples.
- A post written over XRPC is GETtable **with no credentials**, as Turtle
  and as JSON equal to `getRecord`'s `value`.
- Fidelity: a record with a `$link`, `$bytes`, a blob ref, nested arrays and
  objects, unicode keys and values, `i64` bounds — JSON GET, and Turtle GET
  → parse → decode, equal `getRecord`.
- The collection container lists the record, unauthenticated; anonymous
  PUT, POST, DELETE and an anonymous write to its `.acl` are refused; `/~/`
  is refused unauthenticated.
- `putRecord` over an existing rkey changes the resource's ETag and content.
- `deleteRecord` and `applyWrites#delete` remove the resource (404 after);
  `deleteRecord` succeeds when the member already deleted the resource over
  Solid.
- H6: a create and a delete of the same rkey, and a put racing a put,
  issued concurrently many times — afterwards the resource matches
  `getRecord` every time.
- H3: a collection container the member created first, with their own
  `.acl`, keeps it after an XRPC write; a member's edit to brolly's `.acl`
  survives the next write; delete the emptied container, write again → a
  fresh public `.acl`.
- H5: `createRecord` `foo.acl`, `putRecord` `foo.meta`, `swapCommit` and
  `applyWrites#delete` with such keys — 400 with the message, nothing
  committed; an rkey with `:` and `~` works, fetched raw and
  percent-encoded; collection `com.example.meta` works end to end.
- H4: no `Accept` and `*/*` → Turtle; `application/json` → JSON with ETag
  `….json`; `application/json, text/plain, */*` → Turtle;
  `application/json;q=0.5, text/turtle` → Turtle; `application/json` on a
  hand-written Turtle resource, a container, `/profile` and the storage
  description → Turtle, as before; HEAD with `application/json` agrees with
  GET; `If-None-Match` with the JSON tag → 304, with the Turtle tag on a
  JSON request → 200; an AS2 note → its AS2 JSON.
- H7: a resync after deleting a resource over Solid restores it; after a
  record resource is left behind (written, then the record removed from the
  repo directly), removes it; a member's own file and subfolder in
  `/~/com.example.notes/` survive; a resync leaves the WebID's `foaf:name`
  as the member last set it; twice in a row, the second run changes no
  ETag.
- H8: a member at quota gets 400 on `createRecord` and can still
  `deleteRecord`.
- No named graph in the store starts with `at://` after a run of XRPC
  writes (behavioural, not a grep).

## Rollout

Every commit green and deployable, in this order:

1. H5 — only refuses.
2. H0 — the escaping, with its property test; plain keys are unchanged, so
   nothing stored moves.
3. H6 — the mutex; no behaviour change but ordering.
4. H8 — the quota on record writes.
5. H1–H3 together — the move, delete, the ACL, `ingest`'s new signature,
   the moved tests and harmonization call sites — so the pod is never
   half-moved.
6. H7 — resync.
7. H4 — the JSON form, `TOKENS`, the new negotiation.
8. Docs: the roadmap marks part b done and part c next; the member docs say
   records are public Solid resources, that Solid edits to them do not
   reach Bluesky until part c, and what an emptied-and-deleted collection
   does; the 4a spec's strictness list gains H5.

## Decisions

- **A. Allow Solid writes into collections, accept drift until part c**
  (operator, 2026-12-01). The alternative — refuse them via a constraint
  hook — was declined for now; part c brings the hook with the inversion.
- **B. The JSON form is a generic faithful rule** (operator, 2026-12-01),
  not an ATProto-registered media type.
- **C. No migration** (operator, 2026-12-01): the repos are greenfield.
  H7's resync covers development pods.
- **D. Refuse rkeys ending `.acl`/`.meta`** (operator, 2026-12-01) rather
  than escape them, keeping the mapping the identity function.
- **E. The collection ACL is created once, never rewritten**: a member's
  ACL always wins over brolly's default.
- **F. No 406 for JSON** (review, 2026-12-01): a resource with no JSON form
  answers as today, so the only behaviour change is on faithful resources,
  and only for clients preferring `application/json` strictly.
- **I. Resync runs against a stopped server and never touches what a
  record write did not make** (review, 2026-12-01).
- **G. Serialise each member's writes end to end** (review, 2026-12-01)
  rather than version-stamp the pod copy: simplest correct order, and part
  c's inversion keeps it.
- **H. Record writes count against the quota** (review, 2026-12-01), as
  `putPreferences` already does: records are pod data.
