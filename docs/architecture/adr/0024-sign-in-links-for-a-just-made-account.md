# 0024 — Sign-in links for an account the front end just made

**Status:** Accepted (2026-12-07). Extends the service API (docs/signup-api.md);
nothing earlier is reversed.

## Context

An app in front of the instance signs people up through the service API
(`POST /internal/v1/accounts`), which makes the account and no session. The
new member then logs in with the app, a Solid-OIDC client of the instance, and
lands on brolly's login form: the password they typed a moment ago, a second
time. For a sign-up that should feel like one step, that second form is the
seam.

The redirect to brolly can't go: it is how Solid-OIDC gets a token. The login
form can, when brolly already has a session for the browser. Two ways to give
it one:

1. Registration as part of the login (OIDC `prompt=create`): the app starts its
   login, brolly shows `/register` instead of `/login`, and the session that
   registration makes carries the flow on. Standard, and no new power, but the
   sign-up form is brolly's, not the app's.
2. A one-time link the front end mints for the account it just made: the
   browser opens it, brolly starts the session, the app's login finds it.

The second keeps the sign-up in the app, which is the point of an app in front.
Its cost is that the service token, which can already create and delete
accounts, could now sign a browser in as someone.

## Decision

**`POST /internal/v1/accounts/{username}/sign-in-links` mints a link, and
`GET /sign-in?token=` redeems it.** The body may name `next`: a path on the
instance, or an absolute `http(s)` URL without credentials, where the browser
goes once signed in (the front end's own page, which then starts its login).
The answer is `201 {signInUrl, expiresAt}`, `no-store`.

**A link is the first login of a just-made account, nothing more.**

- Only for an account created in the last fifteen minutes, checked in the same
  statement that inserts the link: an established account answers
  `409 account_not_new`, so the token can't be used to get into anyone's.
- One minute, single use. Only the token's hash is stored, as for sessions and
  reset links, and claiming it is one statement.
- Redeeming makes the same session `POST /login` makes (thirty days, the
  `__Host-` cookie on the apex) and is rate-limited per address like it.
- A link that isn't live answers the login form with a `410`: the member can
  still get in with their password.

`/sign-in` is on the door (apex only), for the reason `/login` is. It is a GET
because the browser follows it straight from the front end; nothing emails it,
so a link scanner never sees one.

## Consequences

- An app in front can make sign-up one step: create, mint, redirect. The member
  types their password once, in the app.
- The service token gains a narrow sign-in power: fifteen minutes after making
  an account, for that account. Anyone holding the token could already make an
  account of their own and sign in to it; they can't reach an existing one.
- `next` may be another origin, named by the token holder, never by the link.
  It is an open redirect only for whoever holds the token.
- `prompt=create` (option 1) is still worth doing for apps that aren't in
  front; it doesn't depend on this.
