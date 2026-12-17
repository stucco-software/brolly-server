# Deploying an instance

One image, many instances. Everything that differs between `brolly.id`, a Solid
provider on somebody else's domain, and a community on a subdomain is an
environment variable. Nothing is baked into the build.

For running it on your laptop instead, see [running-locally.md](running-locally.md).

## The two hard requirements

Both of these are load-bearing, and both fail in ways that look like something
else. Read them before provisioning anything.

### 1. A wildcard domain, with the `Host` header intact

Every member lives on their own host. `alice` on an instance based at
`example.org` is `alice.example.org`, and that hostname is how the router tells
a member's pod from the instance itself. So you need **both**:

```
example.org        A/CNAME → the service
*.example.org      A/CNAME → the same service
```

and a wildcard TLS certificate covering `*.example.org`.

A proxy that rewrites or drops `Host` collapses every member onto the apex — the
server will start, serve the landing page, and be quietly broken for every
account on it. Verify with an explicit header before trusting it:

```fish
curl -s -o /dev/null -w "%{http_code}\n" https://alice.example.org/actor
```

**A wildcard certificate covers one level only.** `*.brolly.community` covers
`acme.brolly.community` but *not* `alice.acme.brolly.community`. An instance
based at `acme.brolly.community` therefore needs its own
`*.acme.brolly.community` certificate, per community.

### 2. A persistent volume

Pods are RocksDB stores on disk, not rows in Postgres. `BROLLY_DATA_DIR` —
`/var/lib/brolly` in the image — must be a real volume. A container that
restarts onto empty storage has lost every member's data while Postgres still
insists the accounts exist, which is a worse failure than losing both.

Postgres holds operational state only: users, sessions, invites, OAuth,
repository heads, the PLC log.

## Configuration

| Variable | Required | Default | Notes |
|---|---|---|---|
| `DATABASE_URL` | **yes** | — | Postgres. Migrations run at startup. |
| `BROLLY_BASE_DOMAIN` | **yes** | `brolly.test` | The apex. Baked into every WebID, DID document, actor IRI, OAuth issuer and DPoP `htu`. |
| `BROLLY_INSTANCE_NAME` | no | the base domain | What the instance calls itself in titles and headings. |
| `BROLLY_INSTANCE_DESCRIPTION` | no | `A private community server.` | One line, shown by Mastodon clients. |
| `BROLLY_SOURCE_URL` | no | the upstream repository | Where this instance's source can be obtained. AGPL-3.0 §13 — point it at your fork if you run one. |
| `BROLLY_TERMS_URL` | no | — | Linked in the footer and on the door. Omitted entirely when unset. |
| `BROLLY_PRIVACY_URL` | no | — | Same. |
| `BROLLY_DATA_DIR` | no | `/var/lib/brolly` in the image | Must be the volume mount. |
| `BROLLY_PORT` | no | `3000` | |
| `BROLLY_STATIC_DIR` | no | `/srv/static` in the image | |
| `BROLLY_MAX_UPLOAD_BYTES` | no | `10485760` (10 MiB) | The most one upload may be. Advertised to Mastodon clients as the same number. |
| `BROLLY_POD_QUOTA_BYTES` | no | `1073741824` (1 GiB) | The most a member's pod may hold on disk, store and blobs together. A write that would pass it is a `507`. Bounds what one grant — a public inbox, a shared container — can cost the instance. The default; an admin can set a different quota per member (`brolly-admin quota`, or the console). |
| `BROLLY_PLC_SUBMIT` | no | off | `1` publishes `did:plc` operations to the real directory. |
| `BROLLY_APPVIEW_URL` | no | — | The AppView unimplemented `app.bsky.*` methods forward to, an `https` origin with no path (e.g. `https://api.bsky.app`). Set with `BROLLY_APPVIEW_DID` or not at all; one without the other stops the start. Unset, those methods answer `501`. |
| `BROLLY_APPVIEW_DID` | no | — | That AppView's DID, with no fragment (e.g. `did:web:api.bsky.app`): the audience of the service tokens minted for it. |
| `BROLLY_RELAY_URL` | no | — | A relay to invite to crawl on every start (`com.atproto.sync.requestCrawl`), an `https` origin with no path (e.g. `https://bsky.network`). Retried with backoff until it accepts. Set it only once the instance is on its real domain. |
| `BROLLY_PUBLIC_REGISTRATION` | no | off | `1` opens registration to anyone, on both the `/register` form and the `POST /api/accounts` API. Off, an instance is invite-only. |
| `BROLLY_WWW_REDIRECT` | no | — | Where `www.{base_domain}` goes: an absolute URL (a path prefix is allowed), and every request to the `www` host is sent there with its path and query. Unset, `www` is untouched. |
| `BROLLY_HOME_URL` | no | — | An app in front of the instance: the apex `/` redirects there instead of showing the login form. `/login` still renders. |
| `BROLLY_SIGNUP_URL` | no | — | `/register` redirects there, and the public `POST /api/accounts` is not mounted, whatever `BROLLY_PUBLIC_REGISTRATION` says. Accounts come from the service API. |
| `BROLLY_ACCOUNT_HOME` | no | — | `/account/profile` and `/account/delete` redirect there. |
| `BROLLY_SERVICE_TOKEN` | no | — | Mounts the service API under `/internal/v1/` for an app in front of the instance. At least 32 characters (`openssl rand -hex 32`); shorter stops the start. |
| `BROLLY_DEV_LOCAL_WEBIDS` | no | off | **Development only, never in production.** `1` lets the WebID-document fetcher (and only it) read plain `http://` and reach loopback and private addresses, so an agent served on your machine can be linked. Logged as a warning on every start. See [running-locally.md](running-locally.md) and ADR 0023. |
| `RUST_LOG` | no | `info` | JSON on stdout. |

### `BROLLY_BASE_DOMAIN` is effectively permanent

It is not a display setting. Every identity the instance has ever minted embeds
it, so changing it after members exist orphans all of them: their WebIDs stop
resolving, their DID documents point at a host that no longer serves them, and
every issued token fails its audience check. Decide it before the first
registration, not after.

### `BROLLY_PUBLIC_REGISTRATION`

Off, an instance is invite-only — the default, because an open registration
form is an abuse surface a private community never asked for. Set `1` on a
public deployment (a pod provider with a signup page) and both registration
surfaces open: the `/register` form drops its invite field, and

```
curl -d '{"username":"alice","password":"at-least-12-chars"}' \
  https://your-domain/api/accounts
```

answers `201` with the new member's `username` and `webid` — for a signup
surface on another origin, which the CORS layer answers. A presented invite
is still redeemed under either policy (`invite` in the body, optional),
because the bootstrap admin invite is how an empty instance gets its first
admin on either policy. The API creates no session; the member logs in
through the front door or OIDC like anyone else.

### `BROLLY_WWW_REDIRECT`

`www` is a reserved username, so no member can ever own the host — and the
instance's own pages (the door, the dashboard, the console, OAuth) are
apex-only, so an unconfigured `www.{base_domain}` answers 404 for
everything: a dead host nobody asked for. Point it somewhere:

```
BROLLY_WWW_REDIRECT=https://stucco.software/stuccoid
```

and every request to the host — every method, every path — is sent to that
base with the request's own path and query appended, as a `308`. A deep link
to `www.example.org/pricing` lands on the target's `/pricing`. Point it at
the apex itself and `www` becomes a full alias of the instance's public
surface. The value is validated at startup (an absolute `http`/`https` URL,
no query, no fragment); a typo is a refusal to boot with the value in the
log, not a broken redirect.

### An app in front: `BROLLY_HOME_URL`, `BROLLY_SIGNUP_URL`, `BROLLY_ACCOUNT_HOME`

For a deployment whose public face is another app — StuccoID in front of
`id.stucco.software`. [signup-api.md](signup-api.md) walks through wiring
one up end to end. Each variable hands one of brolly's pages to that app;
unset, brolly serves the page itself. brolly keeps login, consent, security,
connected apps and export. Each value must be an absolute `http(s)` URL, or
the server refuses to start.

Set `BROLLY_SIGNUP_URL` only once the front end can create accounts through
the service API (`BROLLY_SERVICE_TOKEN`), or nobody can sign up. On a new
instance, register the first admin with the bootstrap invite *before*
setting it: once it is set, `/register` redirects and the public
`POST /api/accounts` is gone, so the invite has nowhere to be redeemed.

#### The service API

With `BROLLY_SERVICE_TOKEN` set, the front end runs the account lifecycle
under `/internal/v1/` on the apex. Every call carries
`Authorization: Bearer <token>`; without the right token it answers
`401 {"error": "unauthorized"}`. On a member's subdomain, or with no token
configured, the API does not exist (`404`).

| Method | Path | Body | Success | Errors |
|---|---|---|---|---|
| `POST` | `/accounts` | `{username, email, password}` | `201 {username, email, webId, storage}` | `409 {error: "username_taken" \| "email_taken"}`, `422 {error: "validation", field, reason}` |
| `GET` | `/usernames/{username}` | — | `200 {available: true}` or `{available: false, reason: "reserved" \| "invalid" \| "taken"}` | — |
| `GET` | `/accounts?webId=` | — | `200 {username, email, webId, storage}` | `404` |
| `POST` | `/accounts/{username}/verify-password` | `{password}` | `204` | `401`; `429` past 10 attempts per username per 15 min |
| `DELETE` | `/accounts/{username}` | — | `204` | `404` |
| `POST` | `/password-resets` | `{email}` | `201 {resetUrl, expiresAt}`, or `204` for an unknown email or within five minutes of the last link | — |
| `POST` | `/agents` | `{username, webId}` | `201 {username, webId, clientId, clientSecret}` | `409 {error: "username_taken" \| "webid_linked"}`, `422 {error: "validation", field, reason}`, `422 {error: "webid_unverified", reason}` |
| `PUT` | `/accounts/{username}/files/{*path}` | raw bytes; `Content-Type` is kept | `201 {url}` created, `204` replaced | `404` no account, `413` over 10 MiB, `422 {error: "validation", field: "path" \| "content_type" \| "body", reason}`, `507` over the member's quota |
| `DELETE` | `/accounts/{username}/files/{*path}` | — | `204` | `404`, `422` bad path |

A reset link works once, for an hour, on `/reset` on the apex. brolly sends
no mail; the front end emails the link. Setting a password ends every session
the member has, and the page then sends them to `BROLLY_ACCOUNT_HOME` (or
`/login`).

The file routes write into a member's pod on their behalf, through the same
code a member's own `PUT` of a binary uses, so resource metadata, container
membership, intermediate containers and the pod quota behave identically.
`path` is relative to the storage root and must start with `bt/`: segments use
only `[A-Za-z0-9._-]`, with no `.`/`..`, no empty segment, no trailing `/` and
no `.acl` or `.meta` name. Accepted types are `image/jpeg`, `image/png`,
`image/webp`, `image/gif` and `application/json`. `url` is the file's public
address, `https://<username>.<base domain>/~/<path>`. On the first write,
if `bt/` has no `.acl`, one is created: the owner holds Read, Write and
Control, everyone holds Read, both inherited by everything under `bt/`. An
existing `.acl` is never replaced.

A body that is not readable JSON with the expected fields answers
`422 {error: "validation", field: "body", reason}`. Accounts the service
creates need no invite, whatever `BROLLY_PUBLIC_REGISTRATION` says.

```
curl -H "Authorization: Bearer $BROLLY_SERVICE_TOKEN" \
  https://your-domain/internal/v1/usernames/alice
```

### `BROLLY_PLC_SUBMIT`

Leave it off until the instance is reachable at its real hostname. Identities
are still minted and held locally; `brolly-admin plc-retry` submits them once
the directory can verify the domain. Publishing a `did:plc` that points at a
host you do not control yet is not easily undone.

This and the AppView proxy are the only ATProtocol behaviours that are
gated. Everything else — keys, DIDs, repositories, XRPC, the firehose — is
unconditional by ADR 0016.

### `BROLLY_APPVIEW_URL` and `BROLLY_APPVIEW_DID`

The Bluesky app asks its PDS for timelines, threads and profiles — the
network's aggregate view, which a PDS does not hold. With both set, the
instance forwards every `app.bsky.*` method it does not implement to that
AppView, with a service token the member's key signs in place of the
client's own credential. Without them bsky.app logs in but shows nothing.
For Bluesky's own AppView: `https://api.bsky.app` and `did:web:api.bsky.app`.

## Rate limits, and whose address they key on

The endpoints that take a credential or mint an account are rate limited,
in memory, per instance:

| Gate | Keyed by | Burst, then one attempt per |
|---|---|---|
| `POST /login` | the caller's address **and**, separately, the username | 10, then 30 s |
| `POST /register`, `POST /api/accounts` | the caller's address | 5, then 10 min |
| `POST /account/security` (password change) | the member | 5, then 60 s |
| `POST /internal/v1/accounts/{username}/verify-password` | the username | 10, then 90 s |

A refused attempt is a `429` with `Retry-After` in seconds. The username gate
is what makes rotating addresses worthless against one account; the address
gate is what makes one address worthless against many. The service API's
account creation is not gated: its caller holds the service token and sends
every signup from the same few addresses.

**The caller's address is the rightmost `X-Forwarded-For` entry** when the
header is present — the one the proxy in front of the deployment appended —
and the peer address otherwise. So the server must only be reachable through
that proxy: a client that can reach it directly can send any
`X-Forwarded-For` it likes and pick its own bucket. Railway and the compose
stack both satisfy this. The username and member gates do not depend on the
address at all.

## Claiming a new instance

Registration is invite-only and invites come from an admin, so a brand new
instance has a cycle to break. It breaks itself:

**On every start with zero accounts, the server mints a single-use admin invite
and logs it at `warn`.**

```
{"level":"WARN","fields":{"invite":"a9d8ce…","message":"no accounts yet — register
with this invite to claim the instance; it grants admin, is good for one use, and
is shown on every start until somebody registers"}}
```

Copy the code, open `https://<your-domain>/register`, and use it. The account
you create is an admin, and the console is at `/admin`.

If you miss the line, restart — a new one is minted every start until somebody
registers, and then never again.

**`admin` and `root` are reserved usernames**, along with `api`, `oauth`, `www`,
`mail`, `support` and `brolly`. Usernames become subdomains, so the reservation
is routing, not taste. Pick a real name.

### Afterwards

Members can be disabled, re-enabled and deleted from the console's Members
page. **Disable** signs them out everywhere, revokes every token, code and
agent credential they hold, stops their pod, profile, actor and repository
being served, and tells relays the account is taken down. Nothing is
deleted. **Enable** restores the account, but not the revoked app access:
they log in and authorise their apps again. **Delete** removes the pod and
the account for good, after you type the username. An admin can't do either
to themselves or to the last active admin.

Invites can be minted and revoked from the console, at `/admin/invites`. A
code is shown once, when it's minted, because only its hash is stored. The
same verbs are on the CLI:

```fish
brolly-admin invite --uses 5            # ordinary invites
brolly-admin invite --admin             # hands someone else the instance
brolly-admin promote <username>
brolly-admin demote <username>          # refuses the last active admin
brolly-admin quota <username> 5G        # a member's own quota; `default` clears it
```

`brolly-admin invite --admin` is the one to reach for when handing an instance
to an operator who should not also have the database password: it is a one-time
credential that is spent on redemption, which a `DATABASE_URL` never is.

## Deploying on Railway

Railway supports wildcard custom domains and volumes, which is both hard
requirements met.

1. **Postgres**: add the managed database, and point `DATABASE_URL` at it with a
   reference variable — `${{Postgres.DATABASE_URL}}`.
2. **Service**: deploy this repository. The `Dockerfile` is a release build and
   is what you want; it produces both binaries.
3. **Volume**: mount one at `/var/lib/brolly`. Do this *before* the first boot —
   adding it later starts the instance over.
4. **Domains**: add both the apex and the wildcard as custom domains on the
   service, each targeting port 3000. Railway terminates TLS and forwards `Host`
   unchanged.
5. **Variables**: `BROLLY_BASE_DOMAIN` must match the domains exactly.
6. **Claim it**: read the bootstrap invite out of the deploy logs and register.

`brolly-admin` runs as a one-off command against the same environment, so the
CLI is available without a shell on the container.

## Upgrading

### The session cookie rename: every member logs in again once

The session cookie is now `__Host-brolly_session` (ADR 0018), and a migration
deletes every existing session. The upgrade logs every member out once. There's
nothing to run, and nothing else about their accounts or pods changes. Tokens
held by apps are not sessions and keep working.

### Stage 5a (resource metadata): snapshot first, forward-only

From stage 5a on, each pod records what the server knows about its resources
(whether each one exists, its container, its version and its binary) in a
graph of its own, where no client write can reach it. A pod upgrades itself
the first time the server opens it after the deploy. There's no command to run,
and new pods start on the new layout.

**This is the first change that redeploying the old image can't undo.** The
upgrade moves containment out of each container's own graph, and the old code
reads it only from there. So:

1. **Snapshot the data volume before you deploy.** On Railway, back up the
   service's volume. With docker compose, stop the server and copy the data
   directory (`/var/lib/brolly` in the image, or wherever `BROLLY_DATA_DIR`
   points).
2. Deploy. Pods upgrade as members use them.
3. **To go back, restore the snapshot**, then deploy the old image. Anything
   written after the snapshot is lost.

If the upgrade can't find a pod's storage root, it writes nothing, leaves the
pod as it was and logs at `error`. That pod's LDP reads then answer 404. Only a
pod that was never provisioned can get there.

`brolly-admin acl-uncontain` is gone. The upgrade never lists an `.acl` as a
member, so a pod that was never swept needs nothing more.

### Solid refresh tokens issued before the family migration

`20261026000001_solid_refresh_families` gives every Solid refresh token a
family and an absolute end date. Tokens issued before it keep working: each
becomes its own family, and its absolute end is the sliding expiry it
already had, so nothing a live app holds stops early. Forward-only, like
every migration here.

### Activities stored before `865cc98`

From `865cc98` on, the server chooses the id of every object a member
publishes, and a `Delete` can only remove a graph that arrived embedded in one
of its author's own activities. Activities stored before that commit may embed
object ids the client chose. If one of them embeds a member's own LDP resource,
such as their `/~/.acl`, that member's own `Delete` can still remove it without
a WAC check.

Nobody else can reach it: removal still requires the target and the stored
activity to be on the deleting member's own origin. So this only matters on an
instance where someone already tried the hole on their own account, and no
data migration is shipped for it.

### ATProto OAuth requests pushed before `f2f1982`

From `f2f1982` on, a pushed authorization request is only accepted if the
client's metadata declares its `redirect_uri` and scope. Requests pushed before
the upgrade were never checked, and one can still be approved for up to five
minutes after the deploy, which is how long a pushed request lives. Nothing
needs doing: they expire on their own.

### The firehose's `#sync` rows (`20261209000001_atproto_books`)

Once the firehose log holds a `sync` row, an image older than this migration
can't serve `subscribeRepos`: its reader fails on the row's kind. Roll back
past it only if no `#sync` has been logged yet.

### Rollout 3 (`/~/at/`) and rolling back

Rollout 3 moves every member's ATProto records from `/~/{collection}/{rkey}`
to `/~/at/{collection}/{rkey}` and installs the guard that keeps Solid writes
out of the record places. New pods are laid out that way at registration; a
pod from before is relocated by the recovery pass, a few each minute, or
before its member's next ATProto write. It ships in two deploys, and since
every push to `main` deploys, that means two pushes.

1. **Ship the dormant build first, as its own deploy.** Push only up to
   "fix(atproto): relocation keeps what a clear would lose (stage 4c, H10)":
   `git push origin <that commit>:main`, naming that commit, not `main`.
   That covers the guard ("feat(store): a reserved-space guard, installed nowhere
   (stage 4c, H0)"), the layout ("feat(atproto): the /~/at/ layout and its
   Solid edge, dormant (stage 4c, H0, H2)", which brings the migration
   `20261210000002_atproto_layout`), relocation ("feat(atproto): relocation
   to /~/at/, dormant (stage 4c, H10)") and their fixes. None of it changes
   what the server does. Wait until the deploy is healthy, and let it run.
   It is the build you roll back to, and it already has the migration.
2. **Back up before the switch.** On Railway, back up the service's volume
   and the Postgres database. With docker compose, stop the server, copy
   the data directory, and dump the database.
3. **Deploy the switch-over:** push `main`. That brings "feat(atproto):
   records live under /~/at/, and every pod moves there (stage 4c, Rollout
   3)" together with its review fixes, "fix(atproto): Rollout 3's review
   fixes (stage 4c, H10)" and "fix(atproto): Rollout 3's last review fixes
   (stage 4c, H10)". Never push the
   switch-over commit without them. Its first start records the cutover
   time. The pass logs each pod it moves
   (`a pod was relocated to /~/at/`), and its minute lines count
   `relocated`, `relocations_failed`, `relocations_busy` and
   `relocations_deferred`. It's done when no member's `relocated_at` is
   unset.

**Relocation is one-way.** A relocated pod carries a layout mark, and no
build moves records back. A build from before the dormant one doesn't know
`20261210000002_atproto_layout` and won't start: sqlx refuses a database
that holds a migration the build lacks, so the server crash-loops. **If you
have to revert, revert only to the dormant build from step 1.** Restoring
the step 2 backups instead loses everything written since.

While the dormant build runs over relocated pods, the two layouts drift
apart:

- An ATProto create or update writes its pod copy at the old path,
  `/~/{collection}/{rkey}`. The repo has it, but `/~/at/` doesn't.
- An ATProto delete removes the old-path copy, which isn't there. The
  `/~/at/` copy stays, and Solid apps can still read it, publicly for a
  public collection, until the repair below.
- The guard isn't installed, so a Solid app can write under `/~/at/`.
- A member who registers is not laid out; the pass relocates them later.

**Before rolling forward again, stop the server** and run the switch-over
build's `brolly-admin atproto relocate --all --force` against the same
volume and database. **Rehearse this on the test instance first.** On
Railway, it is a one-off deploy of the switch-over build:

- Set the service's start command to
  `docker-entrypoint.sh brolly-admin atproto relocate --all --force`. A
  Railway start command replaces the image's `ENTRYPOINT`, so without
  `docker-entrypoint.sh` (the repository's, on the image's `PATH`) the
  volume's ownership fix and the drop to the unprivileged user are
  skipped.
- Set the restart policy to Never, and clear the healthcheck path: the
  command exits when it's done and never serves a healthcheck.
- Deploy, and read the report in the deploy log. Railway never runs two
  deployments on one volume at once, so the server is stopped while it
  runs.
- Then restore the start command (empty, so the image's `brolly-server`
  runs), the restart policy and the healthcheck path, and deploy again.

It runs the move again on every member with a repo,
whatever their status and whether or not their pod is marked, one at a
time, and prints a line per member. It carries on past a failure and exits
non-zero if any member failed; fix that member and run it again, since
every step is idempotent. For each pod it:

- writes every record the repo holds to `/~/at/` and clears its old-path
  copy, which brings the window's creates and updates over;
- removes the record resources under `/~/at/` the repo no longer holds,
  which applies the window's deletes;
- keeps an old-path resource a Solid app changed after the cutover, and
  anything at a record's place under `/~/at/` that isn't a record. Both are
  counted (kept, skipped) and named on stderr. A skipped record stays in
  the repo, and once its place is cleared another forced run places it.

Then start the switch-over build (on Railway, the last step above).

### Instance moderation (`INSTANCE_MODERATION`)

Instance moderation (spec `2026-12-18-instance-moderation`, ADR 0028) ships
dormant, like Mastodon Tier 1, behind a const read once at startup. Its
migration (`20261218000001_instance_moderation`) runs with the switch off and
changes nothing. Flip in this order, each its own deploy:

1. **Push with every switch off.** The migration runs; nothing else changes.
2. **Flip `MASTODON_TIER_1`.** Reports are filed through it.
3. **Flip `INSTANCE_MODERATION`.** The console gains Reports and the
   moderation log; reports filed from now on carry evidence.
4. **Check on a test instance first,** with every switch flipped: file a
   report from a second account; remove a post, and a Bluesky record from
   the member remove page (watch it leave bsky.app); restore it; limit,
   suspend and unsuspend.

Turning it off again loses nothing: held posts stay in members' pods, the
log and the limits stay in Postgres, unread, and the console's new routes
answer 404.

## Before pointing a live domain at it

- **`FEDERATION_ENABLED` is `false`.** ActivityPub delivery to remote inboxes is
  off (`adapters/activitypub/src/federation.rs`, ADR 0016). Local delivery works
  and every member has a full identity. Solid and ATProtocol are unaffected —
  this gate is ActivityPub-only. Flipping it is a one-line commit and a redeploy.
- **The typeface is a trial licence.** `server/static/fonts/` ships
  `SerrifCondensed-TRIAL-*`, copied from the marketing site. Fine for a private
  instance; a public deployment needs the licensed cut, and the `@font-face`
  block in `server/static/brolly.css` names the files.
- **There is no email path.** Password reset is not wired to anything, so an
  account whose password is lost needs `brolly-admin` and a database.
- **A pod serves documents** (ADR 0018). A member can host HTML, scripts
  and stylesheets on their own subdomain, and a page there can look like
  anything — the instance's login form included. It cannot *be* the
  instance: a session is only minted on the apex, a form only accepted
  from it. What follows for an operator:
  - A grant on any folder of a pod is script on that pod's whole origin: a
    member who lets someone else write anywhere in their pod has let them
    read whatever a pod-hosted app keeps in the browser for that origin.
  - A pod refuses to serve a service worker, so a pod-hosted app cannot
    register one.
  - A member host answers `frame-ancestors 'self'`, so SolidOS hosted on
    another origin loses its HTML and PDF preview iframes; served from the
    pod itself, it keeps them.
  - Mastodon attachments stay media-only: an HTML or SVG file can live in
    a pod but cannot be attached to a post.
  - **Before deploying this, check one thing in every browser you
    support.** The protection against a member page planting a session
    cookie on the apex rests on browsers refusing *nameless* `__Host-`
    cookies, and the server cannot check that for them. Over HTTPS, on a
    real member subdomain of the instance, open the browser console and run

    ```js
    document.cookie = "=__Host-brolly_session=x; Domain=<apex>; Path=/; Secure"
    ```

    then load the apex and look at the request's `Cookie` header in the
    network panel: it must not carry `__Host-brolly_session=x` or a bare
    `x`. Do it in Chrome, Safari and Firefox. If any of them sends it, do
    not deploy this version — tell whoever maintains the instance which
    browser and version. (ADR 0018, control 6; Chrome 156 was checked only
    over `http://`, which does not isolate this rule.)
