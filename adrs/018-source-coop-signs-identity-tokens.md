# ADR-018: source.coop Signs Identity Tokens for the Proxy

**Status:** Proposed — not implemented
**Date:** 2026-12-07
**RFC:** RFC-001 §7
**Depends on:** ADR-004, ADR-005, ADR-009, ADR-014
**Amends:** ADR-004 (the trusted person issuer), ADR-005 (how a person's identity reaches the proxy), ADR-009 (the issuer list)

---

## Context

A person who signs in to source.coop gets object credentials in five calls. source.coop drives an Ory OAuth2 code flow on the server with the Ory admin key. This takes four calls to Ory and returns an ID token. source.coop then sends the token to the proxy at `/.sts`. Measurements of these calls show that the flow is slow.

The Ory admin key lets source.coop accept a login for any subject. So source.coop already decides which person the token names. Ory adds no check at this step.

A later identity provider that Ory does not support cannot use this flow. This ADR does not add such a provider.

---

## Decision

### source.coop signs the token

After source.coop verifies a session, it signs an ID token for the proxy and sends it to `/.sts`. The flow is one signature and one call. Ory stays in use for sign-in, sessions, and the CLI. The proxy trusts two person issuers: Ory and source.coop. Each issuer has its own audience and its own subject format (ADR-009).

### Claims

The token has these claims:

| Claim | Value |
|---|---|
| `iss` | The issuer URL of the signing service. |
| `aud` | The proxy's audience for this issuer. |
| `sub` | The account id of the person. |
| `iat`, `nbf`, `exp` | Valid for at most 5 minutes. |

The token carries no other claim.

### Subject

The subject is the account id. Service accounts already use their account id as subject, so people and service accounts share one format. The API reads an account by its key. It does not query an index, as it does for an Ory identity id. The token also no longer depends on Ory.

The issuer decides the format of a subject. Ory tokens keep Ory identity ids until the proxy stops trusting Ory. An account id is the key of the accounts table, and no operation renames it. A person with no account gets no token, because that person has nothing to reach.

### The signing key

A managed signing service holds the private key. The key never enters source.coop. source.coop calls the service with the identity of its deployment, not with a stored secret. The algorithm is RS256, which the proxy already pins. The proxy reads public keys from the issuer's JWKS. The service rotates a key by publishing the new key first and removing the old key after the tokens it signed have expired. A token lasts 5 minutes, so the overlap is short.

Each environment has its own issuer. The proxy of an environment trusts only the issuer of that environment.

### Who may sign

Only server code that has verified a session may ask for a signature. The signing function is `server-only`. The token never reaches the browser.

The API does not accept these tokens. Their audience is the proxy. A leaked token fails at the API.

Anything that can call the signer can act as any person at the proxy. The Ory admin key gives source.coop the same power today. This ADR narrows the permission from "administer the identity system" to "sign for the proxy".

---

## Rollout

1. The proxy accepts a second person issuer, with its own audience and subject format.
2. source.coop signs the token and sends it to `/.sts`. The Ory flow stays as a fallback for one release.
3. source.coop removes the fallback and the Ory OAuth2 client settings that only this flow uses.

---

## Consequences

Sign-in still depends on Ory. Only the credential step moves.

---

## Alternatives Considered

**Cache the Ory ID token for each session.** This removes calls for later requests. A new session still pays the full cost, and the dependency on Ory stays.

**Keep the private key in an environment variable.** Any code in the deployment can read and copy the key, and a person must rotate it by hand. A Cloudflare Worker secret has the same limit. The Cloudflare documentation describes no managed signing service.

**Prove the caller with the Vercel deployment token and let the proxy act for a named person.** This needs no signing key. It needs a new rule in the proxy that lets one caller act for any person.

**Make source.coop a full OIDC provider.** The proxy is the only relying party. It needs no authorization or token endpoint.

---

## Open Questions

1. Which signing service? Vercel KMS is in beta. It hosts the JWKS and the discovery document, and it supports one issuer for each environment. Its documentation states no latency, rate limit, or audit log. AWS KMS is generally available and logs each signature in CloudTrail. It needs AWS federation, and source.coop must serve the JWKS. Measure the signing time from a deployed function for both.
2. How does the API tell an Ory identity id from an account id in a proxy assertion?
3. Does source.coop cache a signed token for a person until it expires?
