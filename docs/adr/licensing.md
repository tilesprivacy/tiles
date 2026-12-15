# Licensing (Tiles Plus)

Status: proposed, PR #336

## Context

Tiles Plus is a paid tier ($4/month or $40/year, sold through Polar). It currently unlocks our hosted iroh relays, and more hosted features will hang off it later. We need to:

- tell whether a device has Plus, without the client talking to Polar directly (Polar's customer API is rate limited and can't tie an activation to a device)
- stop one license key from being shared beyond its device limit
- let the client keep working offline for a while
- cut a device off our relays soon after its license ends

## Decision

Three pieces, all in this repo:

| Crate | Runs on | Job |
| :--- | :--- | :--- |
| `crates/tiles-license/core` | client and worker | shared logic: did:key, request signing, tokens, Polar types |
| `crates/tiles-license/worker` | Cloudflare Workers + D1 | the License API, sits between clients and Polar |
| `crates/tiles-relay` | our relay VMs | iroh relay that only admits Plus devices |

```mermaid
flowchart LR
    Client["Tiles client (did:key)"]
    Worker["License API (CF Worker)"]
    D1[("D1")]
    Polar["Polar"]
    Relay["tiles-relay"]

    Client -->|"signed requests"| Worker
    Worker -->|"24h token"| Client
    Worker <--> D1
    Worker <-->|"activate, validate, state"| Polar
    Polar -->|"webhooks"| Worker
    Client -->|"iroh handshake"| Relay
    Relay -->|"access check + 10 min sweep"| Worker
```

### Device identity

Each device already has an Ed25519 key (its iroh endpoint key). Its `did:key` is the device id everywhere: in the API, in D1 and on the relay. Every request to the API is signed with that key (HTTP Message Signatures, RFC 9421) and carries a nonce, so a request can't be forged or replayed. The Polar `activation_id` never leaves the server.

### License API

- `activate`: takes a license key, checks it with Polar, registers this device as one of the key's activations (Polar enforces the 5 device limit) and returns a token.
- `refresh`: issues a new token for an activated device.
- `deactivate`: frees the device's slot.
- `status`: current plan and period for the device.
- `webhooks/polar`: Polar pushes subscription changes here.
- `relay/access` and `relay/access/batch`: used only by relays.

Polar is the source of truth. D1 is a cache of it, kept fresh by webhooks, and `refresh` re-checks Polar live when its copy is older than 12h, so a lost webhook can't keep a lapsed license alive. If Polar is down, refresh falls back to D1 instead of locking people out.

### Tokens

`activate` and `refresh` return a PASETO `v4.public` token (Ed25519 signed, 24h TTL). The client refreshes after 12h. Anything holding the published public key can verify a token offline. Relays use this to turn away unlicensed connects, and future hosted services can do the same.

### Relays

`tiles-relay` is the `iroh-relay` library plus about 400 lines. Every connect goes through two passes:

1. the client sends its license token as the relay auth token. The relay verifies it locally against the worker's published keys: signature, `sub` matches the handshake's endpoint key, not expired, has `plus:relay`. A missing or bad token is denied right there (`token_missing`, `invalid_token`, `token_expired`) without calling the worker
2. a device with a valid token gets at most 6 checks a minute (`rate_limited` past that), then the relay asks `relay/access` for the live answer (5s timeout) and passes the worker's deny reason (`license_revoked`, `device_not_activated`, `relay_unavailable`) back to the client

After that:

- every 10 minutes it sends the list of connected devices to `relay/access/batch` and drops the ones that come back revoked
- if the worker is unreachable for 3 sweeps in a row (30 min), it drops everyone

The relay authenticates to the worker with a shared bearer token, and the worker also requires the call to come from a known relay IP.

## Why

- **Worker in front of Polar:** keeps the Polar token and activation ids server side, ties activations to a device key, and lets us shape errors and rate limits ourselves.
- **Cloudflare Workers + D1:** no servers to run for the API, cheap at our scale, Rust compiled to wasm so `core` is shared with the client.
- **Own did:key and RFC 9421 code:** the existing crates pull in x25519, p256 and other crypto we don't use, which bloats the wasm bundle and slows cold starts. Both formats are small with `sfv` doing the parsing.
- **Stock iroh relay wasn't enough:** it only checks access at connect time, so a device whose license lapses stays connected until it reconnects. Its access check also has no timeout (a hung check hangs the client) and sends no reason on deny.
- **Token before worker on relays:** endpoint keys are free to generate, so checking every connect with the worker lets anyone run up our Cloudflare bill. Per IP limits don't work either: relay users are mostly behind NAT or CGNAT, and one attacker would lock out everyone sharing their IP. A token can only come from a real activation (5 devices per key), so floods cost nothing and the per device limit only ever hits the paying account that abuses it.
- **Polling instead of push for revocation:** the relay already knows who is connected and the worker already knows who has Plus, so a 10 minute sweep needs no extra state. Push can come later.

## Consequences

- Revocation on relays takes up to 10 minutes.
- A worker outage blocks new relay connections right away and drops existing ones after 30 minutes.
- Re-buying after a subscription fully ends gets a new Polar key. The worker moves the customer's devices onto it automatically so they don't re-enter the key everywhere.
- Clients have to send their license token to the relay and swap in the new one after each refresh. A client with an expired token refreshes before it can use the relay.
- A relay fetches the worker's public keys at startup and won't start without them.
- Adding a relay means updating the worker's relay IP allowlist and redeploying it.
- We own a small relay binary that tracks `iroh-relay` releases.

## Not covered here

- Client side integration (tilekit, CLI, UI): separate doc.
- Production setup (Polar products, prod D1, relay VMs, deploy secrets): after merge.
