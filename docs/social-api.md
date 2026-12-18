# A social layer for a front-end-only app

A browser app with no backend can give its users follows, follow requests, notifications and posts, all on the brolly instance they already sign in to. There's no second login and no server of your own. The social data lives in your members' pods, next to everything else your app stores there.

This page uses `https://id.example.org` for the instance. Replace it with yours (for example `https://id.stucco.software`).

## How it fits together

- **One sign-in.** Your app signs the member in with Solid-OIDC, as any Solid app does. The same DPoP-bound token also works on the instance's Mastodon API (the REST API Mastodon apps use, which Mastodon calls its Client API), with full read, write and follow rights (ADR 0025).
- **One graph.** A follow is a real Follow → Accept/Reject exchange, recorded with its date in both members' pods. Every app on the instance sees the same connections.
- **Local only, for now.** Federation is off (ADR 0016). Follows and posts reach members of this instance. A remote handle such as `bob@mastodon.social` returns 404 until the instance federates.

## 1. Sign in

Use [`@uvdsl/solid-oidc-client-browser`](https://github.com/uvdsl/solid-oidc-client-browser). It keeps the DPoP key in IndexedDB, so a reload restores the session without a redirect. The instance is the OIDC issuer:

```sh
npm install @uvdsl/solid-oidc-client-browser
```

```js
import { Session } from "@uvdsl/solid-oidc-client-browser";

const INSTANCE = "https://id.example.org";
const REDIRECT = location.origin + location.pathname;

export const session = new Session({
  redirect_uris: [REDIRECT],
  client_name: "My App",
});

// On every page load: finish a login that just came back, or restore the last one.
export async function start() {
  if (new URL(location.href).searchParams.has("code")) {
    await session.handleRedirectFromLogin();
  } else {
    await session.restore().catch(() => {}); // no stored session: stay logged out
  }
  return session.webId; // e.g. https://alice.id.example.org/profile#me
}

export const signIn = () => session.login(INSTANCE, REDIRECT);
export const signOut = () => session.logout();
```

Without a `client_id`, the library registers your app with the instance dynamically. To use a Client ID Document instead, pass `{ client_id: "https://myapp.example/client.json" }` to `new Session(...)`.

`session.authFetch` attaches `Authorization: DPoP …` and a fresh `DPoP` proof to every request. You never handle the token yourself. When nobody is logged in, it behaves like plain `fetch`.

## 2. Call the Mastodon API

The Mastodon API lives on the **apex** (`https://id.example.org/api/…`), never on a member's subdomain. CORS is open to any origin, and `authorization` and `dpop` are allowed headers, so a page served from anywhere can call it.

```js
async function api(path, { method = "GET", body } = {}) {
  const res = await session.authFetch(`${INSTANCE}${path}`, {
    method,
    headers: body ? { "content-type": "application/json" } : {},
    body: body ? JSON.stringify(body) : undefined,
  });
  if (!res.ok) throw new Error(`${method} ${path} → ${res.status}`);
  return res.json();
}
```

Responses are standard Mastodon entities (Account, Relationship, Status, Notification), so Mastodon's API docs describe their shapes.

## 3. Social features

### Who am I

```js
const me = await api("/api/v1/accounts/verify_credentials");
// me.id is the Mastodon account id; me.acct is the username
```

### Find someone

This call is public. `alice`, `@alice` and `alice@id.example.org` all work.

```js
const alice = await api("/api/v1/accounts/lookup?acct=alice");
```

### List the instance's members

With the instance's Tier 1 switch on, `/api/v1/directory` lists the members who chose to be listed (they sent `discoverable=true` through `update_credentials`). It is public, like Mastodon's:

```js
const listed = await fetch(`${INSTANCE}/api/v1/directory?order=active&limit=40`).then(r => r.json());
```

A member who never chose is not listed, and their Account's `discoverable` is `null`. Don't build a members page on `com.atproto.sync.listRepos`: relays need to crawl every repo, so it includes members who never opted in.

### Search

Signed in, `/api/v2/search?q=…` finds members by username (and, for listed members, by display name), hashtags by prefix, and statuses in your own pod: what you wrote and what was delivered to you. A local status URL or `@user@instance` handle resolves directly.

### Follow and unfollow

Both return the Relationship *after* the action. If the other member approves follows by hand, `requested` is `true` until they decide.

```js
const rel = await api(`/api/v1/accounts/${alice.id}/follow`, { method: "POST" });
rel.following; // true once accepted
rel.requested; // true while pending

await api(`/api/v1/accounts/${alice.id}/unfollow`, { method: "POST" });
```

### Relationships, followers, following

```js
const [r] = await api(`/api/v1/accounts/relationships?id[]=${alice.id}`);
const followers = await api(`/api/v1/accounts/${me.id}/followers`);
const following = await api(`/api/v1/accounts/${me.id}/following`);
```

### Approve or reject follow requests

```js
const pending = await api("/api/v1/follow_requests");
for (const account of pending) {
  await api(`/api/v1/follow_requests/${account.id}/authorize`, { method: "POST" });
  // or …/reject
}
```

### Notifications

Follows and follow requests arrive here, and, with the Tier 1 switch on, mentions, favourites and boosts of your posts:

```js
const notes = await api("/api/v1/notifications");
// [{ type: "follow" | "follow_request" | "mention" | "favourite" | "reblog", account: {...}, status?, created_at }, ...]
```

With the instance moderation switch on, two more types appear:

- `moderation_warning`, when a moderator removes or restores one of your posts, limits or unlimits your account, or enables it after a suspension. It carries Mastodon's `AccountWarning` under `moderation_warning`: `action` is `delete_statuses` for a removal, `silence` for a limit and `none` otherwise; `text` is the moderator's reason; `status_ids` names a removed post. A removed post isn't destroyed: it is in your pod under `/~/moderation/held/`, readable only by you.
- `admin.report`, for admins only, while a report is open. `account` is the reporter and `report` is Mastodon's `Report` entity.

Both can be dismissed like any other, and filtered with `types[]` and `exclude_types[]`.

### Favourites, boosts and mentions

With the Tier 1 switch on, `POST /api/v1/statuses/{id}/favourite` and `/reblog` (and their `un…` pairs) work from any client. A favourite is stored as a `Like` in your pod and reaches only the post's author; a boost is an `Announce` your followers see. Mentioning `@user` in a post addresses them, so they receive it whether or not they follow you; a `direct` post must mention someone. Favourites are not Bluesky likes: nothing here writes to your Bluesky repo.

### Limited accounts

With the instance moderation switch on, an admin can limit an account. Its Account entity says `"limited": true` to everyone but itself. Its posts stay off the public and tag timelines, the directory and search for anyone who doesn't follow it, and its mentions, favourites and boosts don't notify them; an exact `/api/v1/accounts/lookup` still finds it, and its followers see it as before.

### Blocks and mutes

With the Tier 1 switch on, `/api/v1/accounts/{id}/block`, `/mute` and their undos store your choice in `/~/settings/moderation.ttl` in your pod. A block removes follows both ways and hides each of you from the other everywhere the Mastodon API reads.

### Post and read

```js
const status = await api("/api/v1/statuses", {
  method: "POST",
  body: { status: "Hello from My App", visibility: "public" },
});

const home = await api("/api/v1/timelines/home");
await api(`/api/v1/statuses/${status.id}`, { method: "DELETE" });
```

### With the Tier 2, streaming and push switches on

These answer only once the instance turns on `MASTODON_TIER_2`, `MASTODON_STREAMING` or `MASTODON_PUSH` (each alongside Tier 1); until then they answer 404 as before.

- **Tier 2:** bookmarks; editing a post (`PUT /api/v1/statuses/{id}`) with its history and source; polls, voting and results; lists and list timelines; filters (v2 and v1) that warn or hide in every context; followed hashtags in the home timeline; featured hashtags and endorsed accounts on a profile; private notes on accounts; muting a thread; following with boosts off or notifications on; and scheduled posts (`scheduled_at`), which wait in your pod under `/~/scheduled/` until the minute pass publishes them.
- **Streaming:** `wss://{instance}/api/v1/streaming` with the token in the `Authorization` header, the `Sec-WebSocket-Protocol` header or `access_token`. Every stream stock clients open (`user`, `user:notification`, `public`, `public:local`, `hashtag`, `list`, `direct`) is rendered for you as the REST API would render it. `public:remote` is empty.
- **Push:** `POST /api/v1/push/subscription` with a Mastodon app token holding `push`; the instance's key is `vapid_key` on the app and `configuration.vapid.public_key` on the instance. Endpoints must be `https` host names off this instance.

With `BLUESKY_ACCOUNT` on, bsky.app can switch your handle to a domain you control (by a `_atproto` TXT record or `/.well-known/atproto-did`) and back; your username, pod, WebID and Mastodon address never change.

## 4. Your app's own data

For anything the Mastodon API doesn't cover, use the pod directly with the same `session.authFetch`: read and write Turtle or JSON-LD under the member's storage root, and set ACLs. Social actions and your app's data share one login, one owner and one export.

```js
const root = new URL("/~/", session.webId).href; // https://alice.id.example.org/~/
await session.authFetch(`${root}my-app/settings.ttl`, {
  method: "PUT",
  headers: { "content-type": "text/turtle" },
  body: `<#it> <https://schema.org/name> "My App" .`,
});
```

## Things to know

- **Apex only.** A Mastodon API call sent to `alice.id.example.org` is refused. The DPoP proof is checked against the apex URL with the query removed, and `session.authFetch` builds it that way.
- **Inactive members can't act.** A suspended or deleted member's session gets a 401, the same as a missing one.
- **Mastodon apps work too.** Phanpy and other stock clients sign in through the instance's own Mastodon OAuth (`POST /api/v1/apps`), and they see the same follows and posts as your app.
