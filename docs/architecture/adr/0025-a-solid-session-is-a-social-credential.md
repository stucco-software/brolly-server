# 0025 — A Solid session is a social credential

**Status:** Accepted (2026-12-08). Extends the Mastodon Client API and the
publication surface (ADR 0012); nothing earlier is reversed.

## Context

The Tasks app connects people, and a connection there is a fediverse follow:
Bob follows Alice, Alice approves, and both can see it. Tasks signs its members
in with Solid-OIDC, so it holds a DPoP-bound Solid token, not a Mastodon one.
Until now the Mastodon Client API took only Mastodon bearer tokens, and the
outbox only the dashboard's session cookie. A Solid app that wanted to follow
someone had to send its member through a second login, Mastodon's OAuth, for
the same account on the same instance. The decision is one sign-in: a member
signs in once, and every Brolly feature works with that session.

The narrower alternative, a Solid token that reads the social graph but can't
change it, would still need the second login for the one thing Tasks does.

## Decision

**A verified local Solid-OIDC session acts as its member on the Mastodon Client
API and on the outbox, with `read write follow push`.** The token and its DPoP
proof are verified as the pod verifies them (`pod::solid_member`), and the
session then acts under a synthetic grant holding every Mastodon scope. Only a
local, active member qualifies: a linked or foreign WebID verifies as a remote
subject with no account here, and is refused.

**Follows go through a request and an answer (BR2).** A `Follow` makes a
request on the follower's side, and a follower (or, when the followee is
locked, a pending request) on the followee's. The followee's server answers
with `Accept` at once, or on approval through `/api/v1/follow_requests`, or
with `Reject`. Members can't publish an answer themselves. Each side keeps its
own edge in its own pod's `#social` graph, dated (`brolly:{role}Since`) and
naming the `Follow` that made it (`brolly:{role}Via`). An answer counts only
for a `Follow` the right member sent to the right member. An `Undo` of that
`Follow` ends both sides. Answers and `Undo`s go to their target alone, never
to the author's followers: "alice accepted bob" is not a post.

**A WebID and its actor name each other (BR4).** The actor document carries
`webid` (`http://www.w3.org/ns/solid/terms#webid`, typed `@id`): the relation
WebFinger already publishes for the same account. The profile carries
`<#me> foaf:account <actor>` as a reserved, server-derived position: a whole
slot, like `solid:oidcIssuer`, so a member can't write their own there by `PUT`
or `PATCH`. A reader trusts the link only when both sides name each other.

`alsoKnownAs` was the other candidate for the actor's side, and it's the wrong
one: Mastodon reads it as account migration. An account named in
`alsoKnownAs` is an alias that may `Move` its followers to this actor, so a
WebID there would claim the profile as a fediverse account the person migrated
from. `solid:webid` and `foaf:account` are terms that Solid and fediverse
readers already know, and neither has a meaning here that we don't intend.

## Consequences

- Tasks, and any app built the same way, needs one sign-in to follow,
  approve and list people.
- Any Solid app a member signs in to can now post, follow and approve as
  them. A member who grants an app access to their pod grants it their social
  account too. That is the cost of one sign-in.
- Linked and foreign WebIDs are refused on the social surface, because it acts
  as an account and they have none here. They still reach pods by WAC.
- Mastodon bearer tokens are unchanged: their scopes still gate what they do.
- Narrowing this later means scopes on Solid tokens, which Solid-OIDC doesn't
  define today. Until it does, the choice is all of the social surface or
  none.
- Follows are member data: in the pod, in the account export, and published as
  the `followers` and `following` collections, which list only accepted
  follows.
- The two-way link is a deployment fact, derived per request like the issuer,
  so it moves with the base domain and a member's own triples can't forge it.
