# ADR-017: Service Accounts on the Source API

**Status:** Proposed — not implemented
**Date:** 2026-12-06
**RFC:** RFC-001 §7
**Depends on:** ADR-005, ADR-009, ADR-013, ADR-014
**Amends:** ADR-005 (how a service account reaches the API), ADR-009 (who verifies platform tokens), ADR-013 (where a key is accepted), ADR-014 (what a service account may reach)

---

## Context

A service account can use object storage through the data proxy. It cannot use the Source API. Three facts cause this:

- The API accepts Ory access tokens, which resolve only to people. It accepts proxy assertions only on `GET` and `HEAD`, and only the proxy holds them.
- Only the proxy can read an `sck_` key. The key lookup route accepts no other caller.
- ADR-014 limits a service account to `read_data` or `write_data` on single products that its owner owns. It cannot create a product, edit product metadata, or list products it has no grant on.

Some automation needs the API. A pipeline must create products. A catalog job must list every product. This ADR lets a service account call the API with any credential that it can already use, and lets an administrator widen what it may reach.

---

## Decision

### The API accepts every service credential

A **service credential** is an API key (ADR-013) or a token from a platform identity provider (ADR-009).

The API reads the bearer token and picks one verifier. It reads the token without trusting it, as it does for Ory tokens today. A verifier sees only its own tokens.

| Token | Verifier | May write |
|---|---|---|
| `sck_` key with a valid checksum | API key | Yes |
| JWT with an Ory issuer | Ory access token | Yes |
| JWT with a platform issuer | Platform token | Yes |
| Any other JWT | Proxy assertion | No |

Each verifier returns the same session as every other verifier. A service account then has the same memberships and the same authorization rules for every credential. A bearer that fails verification never falls back to the cookie.

**API key.** The API hashes the key and reads the key record. It applies the same checks as the proxy lookup route in ADR-013. The API reads the record on each request, so it refuses a revoked key on the next request. It refuses a key that has no expiry when the account has the `PLATFORM_READ` flag.

**Platform token.** The API verifies the signature against the issuer's keys. It pins `RS256`. It requires the audience that the API is configured with, which is the API's own origin by default. A token minted for another service fails. The API then asks whether the named service account trusts the token's issuer and subject (ADR-014).

A platform token does not name an account, and several accounts may trust one subject. The caller names the account in the request header `Source-Account`, as it names the account in `RoleArn` for the proxy. A missing header refuses the token. The API does not infer the account. If a second account later trusts the same subject, an inferred account would be wrong. A key names its own account. If the request also has `Source-Account`, the two must match.

The trust check is one function. The API trust route and this verifier both call it. The API records each use of a trust, as it does now.

The API answers every failure with the same 401 problem. The failures are: no `Source-Account`, an unknown account, an account that is not a service account, and an untrusted subject. The answer does not show whether the account exists.

The API keeps its own list of platform issuers in its configuration. To add an identity provider, add its issuer to the list. The API code does not change. A credential that is not OIDC needs a new verifier.

The session records the credential: the key id, or the issuer and subject. The API logs this value with each write.

### What a service account may reach

A grant has three scopes.

| Scope | Mechanism |
|---|---|
| One product | A membership with a `product_id`. |
| Every product of one account | A membership with no `product_id`, on the owner's account. |
| Every product on the platform | A flag on the service account that only an administrator sets. |

This ADR adds the role `write_metadata`. It allows a service account to edit product metadata. When the grant covers an account, it also allows the service account to create products in that account. The `CREATE_REPOSITORIES` flag of that account still applies. A service account creates each product as private. Only a person changes visibility. The role does not allow deletion or membership changes. The authorization rule that now refuses every product creation by a service account changes to allow this case.

A service account that has `read_data` can already read a private product. No new read role is needed.

The platform scope is one flag, `PLATFORM_READ`. It lets a service account list and read every product and account, including private and disabled products. Only an administrator can set it, because only an administrator can change account flags. The flag does not make the account an administrator. It does not allow access to object data, which stays with the proxy and the memberships. A key for an account with this flag must expire. Platform-wide writes are deferred.

No scope allows a service account to delete a product, change a membership, change a flag, manage a data connection, or manage a service account. A service account still has no rights over itself.

A grant on an account is limited to the account that owns the service account. A grant on another account's products is deferred.

---

## Rollout

1. The API accepts keys and platform tokens, records the credential, and limits requests.
2. The role `write_metadata` and the account scope, with a scope choice in the grant dialog.
3. The `PLATFORM_READ` flag, with an administrator screen.

Each step ships with its `/api/v1` endpoint and its tests.

---

## Consequences

`PLATFORM_READ` is the largest grant that an account can have without the administrator flag. A leaked key for such an account exposes every private product record.

---

## Alternatives Considered

**Allow `maintainers` for service accounts.** The role also manages memberships. ADR-014 excludes that on purpose.

**Exchange a credential for a short API token (RFC 8693).** This gives one session format and a short revocation window. It adds a call and a second token for every client. ADR-013 rejected the same shape for the proxy. If ADR-018 is accepted, the signing service it describes makes this exchange cheap to add later.

**A full policy table (ADR-010).** This is the long-term design. The three scopes map to its resource patterns, so this ADR does not block it. The table is more than these cases need.

---

## Open Questions

1. How do the proxy and the API keep the same list of platform issuers? ADR-018 adds a second person issuer for the proxy. It does not answer this question for platform issuers.
2. What limits key lookups at the API? The proxy limits exchanges by client address. That limit does not suit CI runners that share addresses.
3. Does a service account of one owner need access to another owner's products? The owner of those products must agree.
