# Architecture Decision Records

One decision per file. ADRs append; they don't get rewritten. If a decision is
reversed, mark its status `Superseded by NNNN` and write a new ADR explaining
the reversal.

The locked decisions D1–D16 live in
[`../../greenfield-implementation-plan.md`](../../greenfield-implementation-plan.md) §1.
Reversing one of those requires an ADR here that supersedes that row.

## Format (Michael Nygard)

```markdown
# NNNN — Short title

**Status:** Accepted (YYYY-MM-DD)

## Context
What was happening, what alternatives existed.

## Decision
The choice we made, in active voice.

## Consequences
What follows. Both intended outcomes and accepted tradeoffs.
```

Keep them to a screen or two.

## Index

| # | Title | Status |
|---|-------|--------|
| [0001](0001-locked-decisions-live-in-the-plan.md) | Locked decisions live in the plan, not in ADRs | Accepted |
| [0002](0002-adopt-atrium-for-atproto.md) | Adopt `atrium-*` for ATProtocol primitives | Accepted |
| [0003](0003-activitypub-federation-licence.md) | Adopt `activitypub_federation`; brolly is AGPL-3.0-or-later | Accepted |
| [0004](0004-design-tokens-from-batklubb.md) | Design tokens from båtklubb; components hand-authored | Accepted |
| [0005](0005-instance-wide-read-inventory.md) | The instance-wide read inventory | Accepted |
| [0006](0006-store-budget.md) | Store budget: what a pod actually costs | Accepted |
| [0007](0007-refuse-rdf-xml-on-input.md) | Refuse RDF/XML on input | Accepted |
| [0008](0008-oauth-endpoint-layout.md) | OAuth endpoint layout: discovery, not shape-sniffing | Accepted |
| [0009](0009-reserved-paths-on-user-subdomains.md) | Reserved paths on user subdomains | Superseded by 0010 |
| [0010](0010-user-storage-root.md) | All user LDP content under `/~/` | Accepted |
| [0011](0011-consent-scope-vocabulary.md) | One consent vocabulary across three protocols | Accepted |
| [0012](0012-publication-surface.md) | The publication surface is the AS2 outbox | Accepted |
| [0013](0013-binary-resources-as-content-addressed-blobs.md) | Binary resources are content-addressed blobs beside the graph | Accepted |
| [0014](0014-local-delivery-is-in-process.md) | Local delivery is in-process; outbound signing stays dormant | Accepted |
| [0015](0015-mastodon-status-id-scheme.md) | Mastodon status IDs must be sortable, not numeric | Accepted |
| [0016](0016-the-federation-switch-is-activitypub-only.md) | The federation switch is ActivityPub-only | Accepted |
| [0017](0017-read-access-follows-the-publication.md) | Read access follows the publication | Accepted |
| [0018](0018-a-pod-serves-documents.md) | A pod serves documents | Accepted |
| [0019](0019-the-owner-always-has-full-access.md) | The owner always has full access | Accepted |
| [0020](0020-client-credentials-for-linked-webids.md) | `client_credentials` for linked WebIDs — the CSS agent model | Accepted |
| [0021](0021-agent-provisioning-lives-in-the-admin-console.md) | Agent provisioning lives in the admin console | Accepted |
| [0022](0022-the-pod-is-the-core.md) | The pod is the core; protocols are interfaces | Accepted |
| [0023](0023-local-agent-webids-and-agent-provisioning-in-the-service-api.md) | A development flag for local agent WebIDs, and agent provisioning in the service API | Accepted |
| [0024](0024-sign-in-links-for-a-just-made-account.md) | Sign-in links for an account the front end just made | Accepted |
| [0025](0025-a-solid-session-is-a-social-credential.md) | A Solid session is a social credential | Accepted |
| [0026](0026-protocol-uploads-are-cleaned.md) | Protocol uploads are cleaned, member files never | Accepted |
| [0027](0027-mastodon-social-state-in-the-pod.md) | Mastodon social state lives in the pod | Accepted |
| [0028](0028-a-removal-moves-into-the-members-hold.md) | A removal moves into the member's hold | Accepted |
| [0030](0030-mastodon-live-events-and-device-state.md) | Live events, push and scheduled posts: pointers in process, device state in Postgres | Accepted |

## When to write one

Whenever a decision constrains future code organization or routing, picks one
approach where several are defensible, or documents a tradeoff that would
surprise a maintainer in six months. If you can't state the Context in 4–6
lines, it isn't ADR-worthy yet.
