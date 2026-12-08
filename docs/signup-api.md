# Signing people up from your own app

An instance can hand its signup to another app: your site sells or explains
the product, takes the signup, and creates the account on brolly through a
server-to-server API. brolly keeps login, consent, security settings,
connected apps and export. This is how `coop.stucco.software` (StuccoID)
works in front of `id.stucco.software`.

The reference for every variable and status code is
[deploying.md](deploying.md), under "An app in front". This page is the
walkthrough.

## What you need

- A running instance with its admin claimed. Register the first admin with
  the bootstrap invite **before** setting `BROLLY_SIGNUP_URL`. Once that's
  set, `/register` redirects to your app and the invite has nowhere to go.
- A server-side component in your app. The service token creates and deletes
  accounts, so it must never reach a browser.

## 1. Configure the instance

Generate a token (`openssl rand -hex 32`, at least 32 characters) and set it
on **both** sides:

| On brolly | Value |
|---|---|
| `BROLLY_SERVICE_TOKEN` | the token. Mounts the API at `https://<instance>/internal/v1/`. |
| `BROLLY_SIGNUP_URL` | your signup page, e.g. `https://example.org/join`. `/register` redirects there and the public signup API is switched off. |
| `BROLLY_HOME_URL` | optional: the instance's `/` redirects to your site instead of showing the login form. |
| `BROLLY_ACCOUNT_HOME` | optional: brolly's profile and delete-account pages redirect to your app. |

Set the URLs only once your app can actually create accounts. Until then,
nobody can sign up. Each URL must be absolute `http(s)`, or the server
refuses to start and logs why.

On Railway, set these as variables on the brolly-server service. The service
redeploys on save.

In your app, keep the API base and token as server-only secrets:

```
BROLLY_API=https://id.example.org/internal/v1/
BROLLY_SERVICE_TOKEN=<the same token>
```

## 2. The calls

Every request carries `Authorization: Bearer <token>`. JSON in, JSON out. A
wrong or missing token is `401 {"error": "unauthorized"}`.

### Check a username as the user types

```
GET /internal/v1/usernames/alice
→ 200 {"available": true}
→ 200 {"available": false, "reason": "reserved" | "invalid" | "taken"}
```

Usernames become subdomains (`alice.id.example.org`): 2–32 characters of
lowercase letters, digits and hyphens, not starting or ending with a hyphen.
Infrastructure names like `admin`, `www`, `mail` and `support` are reserved.
Check here rather than copying the rules into your app.

### Create the account

```
POST /internal/v1/accounts
{"username": "alice", "email": "alice@example.com", "password": "at least 12 characters"}

→ 201 {"username": "alice", "email": "alice@example.com",
       "webId": "https://alice.id.example.org/profile#me",
       "storage": "https://alice.id.example.org/"}
→ 409 {"error": "username_taken" | "email_taken"}
→ 422 {"error": "validation", "field": "username" | "email" | "password" | "body", "reason": "…"}
```

No invite is needed, whatever `BROLLY_PUBLIC_REGISTRATION` says: holding the
token is the admission. The account is a full member with a pod, an
ActivityPub actor and an ATProto identity. The `reason` on a 422 is written
for people and can go straight onto your form.

No session is created. Send the new member to log in (below), or sign them
in with a link first, so the login doesn't ask for the password again.

### Sign a just-made account in

```
POST /internal/v1/accounts/alice/sign-in-links
{"next": "https://example.org/welcome"}

→ 201 {"signInUrl": "https://id.example.org/sign-in?token=…", "expiresAt": "…"}
→ 404 {"error": "not_found"}
→ 409 {"error": "account_not_new", "reason": "…"}
→ 422 {"error": "validation", "field": "next" | "body", "reason": "…"}
```

Send the browser to `signInUrl`. brolly starts a session and redirects to
`next` (a path on the instance, or an absolute `http(s)` URL; the dashboard
without one). From there, your app's login finds the session and goes straight
through, past the login form. A link works once, for a minute, and only for an
account made in the last fifteen minutes (ADR 0024): it is the first login of
an account you just made, never a way into an established one. A used or
expired link shows the login form.

### Log people in

Logging in happens on brolly, not through the API. Your app is a Solid-OIDC
client of the instance: register it with a Client ID Document (a public JSON
file your app serves) and send people to the instance to sign in. They type
their password on brolly's page, so your app never sees it.

A minimal client document, served at `https://example.org/client.json`:

```json
{
  "@context": ["https://www.w3.org/ns/solid/oidc-context.jsonld"],
  "client_id": "https://example.org/client.json",
  "client_name": "Example",
  "redirect_uris": ["https://example.org/auth/callback"],
  "post_logout_redirect_uris": ["https://example.org"],
  "grant_types": ["authorization_code", "refresh_token"],
  "scope": "openid webid offline_access",
  "response_types": ["code"],
  "token_endpoint_auth_method": "none",
  "application_type": "web"
}
```

The issuer is `https://id.example.org`. Any Solid-OIDC library works, for
example `@inrupt/solid-client-authn-browser`. The session gives you the
member's WebID. Turn that back into an account with:

```
GET /internal/v1/accounts?webId=https%3A%2F%2Falice.id.example.org%2Fprofile%23me
→ 200 {"username", "email", "webId", "storage"}
→ 404
```

### Confirm a password before something drastic

For a "type your password to delete your account" step:

```
POST /internal/v1/accounts/alice/verify-password
{"password": "…"}
→ 204                                  correct
→ 401 {"error": "bad_credentials"}     wrong (a bad token is also 401, but says "unauthorized")
→ 429                                  past 10 attempts per username per 15 minutes
```

### Delete an account

```
DELETE /internal/v1/accounts/alice
→ 204, or 404 if there was no such account
```

This removes the account and its pod. It can't be undone.

### Password resets

brolly sends no email. Your app asks for a link and sends it:

```
POST /internal/v1/password-resets
{"email": "alice@example.com"}
→ 201 {"resetUrl": "https://id.example.org/reset?token=…", "expiresAt": "…"}
→ 204   unknown email, or a link was already issued in the last five minutes
```

Treat 201 and 204 the same way in your UI ("if that address has an account,
we've sent a link") so the form doesn't reveal who has an account. A link
works once, for an hour. Setting a new password ends all of the member's
sessions, then sends them to `BROLLY_ACCOUNT_HOME` (or `/login`).

### Provision an agent

An agent is a service with its own WebID that reads and writes people's
pods with its own credentials: the `client_credentials` grant (ADR 0020).
One call creates its account, links its WebID and mints a credential pair,
the same three steps as the console's Agents tab:

```
POST /internal/v1/agents
{"username": "graph-knower", "webId": "https://knower.example.org/agent#it"}

→ 201 {"username": "graph-knower", "webId": "https://knower.example.org/agent#it",
       "clientId": "…", "clientSecret": "…"}
→ 409 {"error": "username_taken" | "webid_linked"}
→ 422 {"error": "validation", "field": "username" | "webId" | "body", "reason": "…"}
→ 422 {"error": "webid_unverified", "reason": "…"}
```

Before anything is created, brolly fetches the WebID's document (as RDF,
over HTTPS) and requires it to name this instance as
`solid:oidcIssuer <https://id.example.org>` on the WebID itself. If it
doesn't, or can't be fetched, the answer is `webid_unverified` and nothing
is created. A WebID this instance hosts can't be linked (`validation`,
`webId`).

The secret is shown once, on this response (`Cache-Control: no-store`), and
only its hash is stored. Every answer carries `no-store`. Exchange the pair
at the token endpoint with `Authorization: Basic` (id and secret,
URL-encoded, joined with `:`), a DPoP proof, and
`grant_type=client_credentials&scope=webid`. brolly checks on every request
that the WebID is still linked and that its document still names the
issuer, so the agent's WebID document has to stay reachable. People grant
the agent access by naming its WebID in their ACLs. To revoke it, unlink
the WebID in the console.

For an agent on your own machine, see `BROLLY_DEV_LOCAL_WEBIDS` in
[running-locally.md](running-locally.md).

## 3. A minimal client

StuccoID's whole integration is one server-side module. The core of it:

```js
const BASE = process.env.BROLLY_API          // https://id.example.org/internal/v1/
const TOKEN = process.env.BROLLY_SERVICE_TOKEN

async function brolly(method, path, body) {
  const res = await fetch(new URL(path, BASE), {
    method,
    headers: {
      Authorization: `Bearer ${TOKEN}`,
      Accept: 'application/json',
      ...(body && { 'Content-Type': 'application/json' })
    },
    body: body && JSON.stringify(body)
  })
  const data = res.status === 204 ? null : await res.json().catch(() => null)
  return { status: res.status, data }
}

// await brolly('GET', 'usernames/alice')
// await brolly('POST', 'accounts', { username, email, password })
```

Note there's no leading slash on the path: `new URL('accounts', BASE)` keeps
`/internal/v1/`, while `new URL('/accounts', BASE)` drops it.

## 4. Check it works

```sh
curl -H "Authorization: Bearer $BROLLY_SERVICE_TOKEN" \
  https://id.example.org/internal/v1/usernames/alice
```

`{"available": true}` means the token and the API are both live. A 404 means
the token isn't set on brolly, or you're calling a member's subdomain instead
of the instance's own host. A 401 means the two sides have different tokens.
