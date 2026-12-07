# ADR-0039: Edge tokens expire, refresh themselves while in use, and can be revoked

## Status

Draft — proposed 2026-12-07. Refines
[ADR-0031](../accepted/0031-daemon-cli-split.md) Appendix A, which
accepted expiry caveats and root-key rotation as the only answers to
revocation. The lifetimes, the client refresh, the settings, where
revocations live and what a restore must say were decided by the
maintainer on [#404](https://github.com/bricef/factor-q/issues/404) on
2026-12-07. Four other choices are marked *Proposed* below, for the
maintainer to confirm or reverse at acceptance. The mechanism (token
layout, messages, file handling, command output, the restore procedure)
is in the design note
[Edge token lifecycle](../../design/aspirational/edge-token-lifecycle.md).

## Context

An edge token today carries a principal and grants, and nothing else.
`verify_token` checks only its signature. The admin token in
`<state>/edge/admin.token` is an all-authority credential for as long as
the identity exists. No token can be withdrawn except by rotating the
identity, which re-pins every client. The daemon never learns which
attenuated tokens exist
([cleanroom review](../../reviews/2026-07-25-factor-q-cleanroom-review.md),
§3.4).

The maintainer's decisions of 2026-12-07 appear as such below: the
lifetimes and the host renewal (§3, §4), the client refresh (§5), the
settings and the switch that disables expiry (§3), where revocations
live (§7), and what a restore says (§8).

The design works within what exists. `fqd.toml` is the daemon's
configuration and `fq.toml` the client's. `fq` keeps its pairings in
`connections.toml`. The dashboard takes its token from `FQ_EDGE_TOKEN`
and dials afresh for each page. On the dogfood instance, the daemon
container's own `fq` shares the daemon's volume, and the health check,
the unattended backup and the unattended deploy all reach the daemon
through it. A deploy reports success without waiting for the daemon's
health. `main` deploys every hour, so a schema step runs unattended
([#1150](https://github.com/bricef/factor-q/issues/1150)), and a
rollback cannot cross one
([#752](https://github.com/bricef/factor-q/issues/752)).

Authentication sits beneath the RPC contract (ADR-0031). A command
answers with a receipt, never with state, and declares the authority it
needs ([ADR-0006](../accepted/0006-registry-first-api.md) D3). `fq-edge`
links no SQL. The project is pre-alpha, with no back-compatibility
shims. [#362](https://github.com/bricef/factor-q/issues/362) moved the
identity to the state directory; the stores stayed under the cache
directory. [#545](https://github.com/bricef/factor-q/issues/545) left
a rule: a daemon that loaded its identity never mints a second admin
token.

## Decision

### 1. Every block carries an id, an issue time and an expiry

Every block of a token carries a `token_id` (128 random bits, drawn
fresh when the block is made), an `issued_at` and an `expires`, the
expiry also written as a biscuit check on time. The authority block
adds the principal and grants. An attenuation block adds its narrowing
and an optional label as facts, and only the checks those facts
determine; a block in any other form is not recognised, which is what
lets the daemon read, list, hold to the ceiling and rebuild an
attenuation it never saw. Ids are stable across refresh and distinct
within a token. A token carries the ids of all its blocks, so revoking a
token revokes everything attenuated from it. With expiry off, blocks
carry no times.

### 2. What the daemon checks

When a client connects, `verify_token` refuses the token, and says why,
if any of these holds:

1. Its signature chain does not verify under the root key: *not
   recognised*.
2. A block is not in the form of §1, two of its blocks share an id, or
   one of its ids is in the register (§7) under a different parent.
   While expiry is on, a block without its times is not in the form
   either: *not recognised*. A block that reused its parent's id would
   make revoking the narrower token revoke the broader one.
3. Its expiry, the earliest of its blocks' expiries, has passed by the
   daemon's clock: *expired*.
4. While expiry is on, an attenuation block's `expires` minus its
   `issued_at` is longer than `scoped_max_lifetime`, or its `issued_at`
   is more than `clock_skew` ahead of the daemon's clock: *refused*,
   naming the limit.
5. One of its ids is on the revocation list: *revoked*.

On every request after that, the daemon checks again. Biscuit is given
the current time, so an expired token fails its own checks, and the
token's ids are looked up in the list, so a revocation reaches
connections that are already open.

The daemon's clock alone decides expiry. A client's clock matters only
for the issue time `fq token attenuate` writes, which is where the skew
tolerance applies. `fqd` hands the edge the revocation lookup, so
`fq-edge` stays free of SQL.

### 3. Lifetimes and their settings

The settings are durations in the form `[events] max_age` uses.

| File and table | Key | Default |
|---|---|---|
| `fqd.toml` `[edge.tokens]` | `expiry` | `true` |
| | `admin_lifetime` | `"30d"` |
| | `admin_renew_before` | `"7d"` |
| | `scoped_max_lifetime` (the ceiling) | `"7d"` |
| | `refresh_window` | `"7d"` |
| | `clock_skew` | `"5m"` |
| `fq.toml` `[token]` | `scoped_lifetime` (the attenuation default) | `"24h"` |

Each setting lives with the binary that applies it: `fq token attenuate`
works offline, so the attenuation default is the client's, and the
daemon tells each client when to refresh (§5), so the window is the
daemon's. The daemon refuses to start on settings that contradict one
another. A token is due for refresh when it has `refresh_window` or less
to live, or half its lifetime if that is shorter; otherwise a 24-hour
token would be due on every connection.

*Proposed:* the ceiling bounds each token's own lifetime, and nothing
bounds a chain of refreshes. A token may be refreshed for as long as it
is in use and not revoked, and revocation is what stops it. The ceiling
defaults to 7 days, so an operator can give an idle client a longer
life.

**`expiry = false`** turns expiry off altogether. The daemon mints
tokens without times, and enforces no ceiling and no skew. A token that
carries times is due at once, and is rebuilt without them.
`fq token attenuate` writes no times when the token it narrows carries
none, which is how a client working offline learns the setting. The
other keys are ignored, each one that is set gets a WARN, and the daemon
says at start, loudly, that expiry is off. Ids and revocation work as
before.

### 4. The admin token on the host

At start and every hour, the daemon reads `<state>/edge/admin.token`.
If the token is valid and due, the daemon renews it, with the same id
and fresh times; with expiry off, a token is due when it carries times.
*Proposed:* if the file is missing or unreadable, or its token is not
recognised, has expired or is revoked, the daemon mints a new admin
token with a new id and logs a WARN. This reverses
[#545](https://github.com/bricef/factor-q/issues/545)'s rule. It is what
lets clients on the host recover by themselves (§6), and it is how the
admin token is rotated: revoke its id, and a new one is written at
once. The file is replaced atomically and never printed. Every copy of
the admin token shares one id.

### 5. Clients refresh their own tokens

The refresh is part of the connection preamble, not a registry
operation. A client that can store a token says so in its preamble;
when its token is due, the daemon's answer carries a refreshed token.
Every answer carries the token's expiry, or the reason for a refusal.
Only the presented token can be refreshed, and only while it passes §2.
The daemon rebuilds it block for block, with the same ids, principal,
grants, narrowing and labels, and fresh times: `admin_lifetime` for the
authority block, each attenuation block's own original lifetime for
that block. The token gets no more authority, and an attenuation stays
under the ceiling. The old token stays valid until its own expiry: a
token is often held by several clients, and revoking on refresh would
cut the others off, while revoking the shared ids reaches every copy.

`fq` stores a refreshed token atomically, and only over the token it
presented. The dashboard keeps its live token in a file, seeded from
`FQ_EDGE_TOKEN`, which stays. A seed different from the one that filled
the file replaces the file's token once the daemon accepts it. A
dashboard with no usable token stays up and says it is not paired.

### 6. A client on the daemon's own host pairs itself

`fq` pairs itself from the daemon's own files when it can read them and
either has no pairing or has its token refused. The files are
`admin.token`, `fingerprint` and `address`; the daemon writes `address`
beside `fingerprint` at every start. `fq` takes the address it is given,
else its configured one, else its single pairing, else the daemon's
file. It dials pinned to that fingerprint, so the token goes only to the
daemon that holds the identity. This covers the daemon container's own
`fq`, which therefore recovers by itself from
the upgrade, from a revoked admin id, from an old backup restored, and
from expiry turned off and on again. A client elsewhere re-pairs by
hand.

### 7. Revocation

One schema step adds two tables to the control-plane store: the
revocation list, and a register of every id the daemon has minted or
seen. The step creates tables and touches no existing row. The
operations form a `token` domain. `token.list` and `token.get` need
`read:token`. `token.revoke` needs `grant:token`; it takes an id, or a
token whose own id it revokes, never an ancestor's.

*Proposed:* a token may revoke its own id and the ids attenuated from
it, and never an id above its own. Only an admin token (the authority
block alone) may revoke any id.

*Proposed:* each revocation is also a `token.revoked` event, for the
audit trail. The list itself lives only in the store.

A revocation takes effect at the next request, and it cannot be undone.
When the daemon opens a control-plane store it has just created, under
an identity it loaded rather than minted, it warns at start and raises
an operator alert: every earlier revocation is gone.

### 8. Restore

A restore warns, before it acts, that it loses every revocation made
after the backup was taken. Two `fqd` subcommands carry the live list
across while the stack is down. They run on `fqd` because the store is
`fqd`'s, and during a restore there is no daemon to ask.
`fqd revocations export` reads the list read-only. If the list cannot be
read, the restore stops and brings the stack back up, unless the
operator passes `--lose-revocations`. `fqd revocations import` only ever
adds rows, only onto the same edge identity, and runs before the stack
comes up.

### 9. Tokens minted before this change

They carry no id and no expiry, and §2 refuses them as *not recognised*.
No shim reads them or upgrades them, and a refresh cannot rebuild them.
The daemon replaces the host file's token with one in the new form
(§4), and clients on the daemon's host pair themselves again from it
(§6). A dashboard says it is not paired until it is given a new seed
(§5). A client on another machine re-pairs by hand.

The preamble's answer changes shape (§5), so an `fq` and an `fqd` from
either side of this change cannot talk to each other.

### 10. What this decision does not cover

- **Where the stores live.** The revocation list sits in the
  control-plane store, under `[cache] directory`; [#362](https://github.com/bricef/factor-q/issues/362) moved the
  identity, not the stores. A cleaner that empties the cache directory
  loses the revocations, along with the archive and the trigger claims,
  and the daemon says so (§7). An operator who backs up only
  `<state>/edge/` keeps the identity without its revocations.
- **A rollback across this change.** Its schema step and its token form
  make it one-way. A build from before it refuses the migrated store
  ([#752](https://github.com/bricef/factor-q/issues/752)) and can use no token this build mints, since it gives the
  expiry check no time. The way back is the backup taken before the
  upgrade.
- **Per-client tokens at pairing.** A client that must be revocable on
  its own gets an attenuation, which has its own id.
- **Rotating the root key or the certificate.** It is still deleting
  `<state>/edge/` and restarting.
- **fq-store's grant tokens**, which have their own expiry and
  revocation.
- **mTLS.** ADR-0031's deferral stands.
- **Comparing the pinned fingerprint in constant time**, which [#404](https://github.com/bricef/factor-q/issues/404) also
  asks for. It is a fix, not a decision.
- **Pruning the register or the list.** Neither is swept.

## Consequences

- A leaked token that is never used dies at its expiry. A token in use
  refreshes itself, whoever holds it; revocation is what stops it.
- A client on another machine that sits idle past its token's expiry
  re-pairs by hand. Clients on the daemon's host never need a person,
  and a dashboard that loses its token stays up and says so.
- Anyone who can read the daemon's state directory can pair as admin,
  as they always could by reading the file.
- Revoking the admin token cuts off every client paired from it and
  every attenuation of it, until each pairs again.
- The register lists only the attenuations the daemon has seen. The
  daemon reads the revocation list on every request.
- Expiry follows the daemon's clock: a clock that jumps forward expires
  tokens early, and one that jumps back extends them.
- Each refresh leaves one more valid copy of a token until the older
  copy expires.
- `fqd` takes subcommands for the first time.
- Attenuation is limited to the form `fq-edge` writes. A token that
  other biscuit tooling extends is refused.

## Alternatives considered

- **Refresh as a registry command, `token.refresh`.** A command answers
  with a receipt and declares an authority, but a refresh must be open
  to every valid token. Refresh is authentication, which ADR-0031 puts
  beneath the contract.
- **A refresh revokes the token it replaces.** That cuts off the other
  holders of a shared token, and two `fq` processes would revoke each
  other's tokens.
- **A new id at every refresh, with the lineage kept in the store.**
  Revoking would mean walking the lineage. Stable ids reach every copy
  from the token alone.
- **Biscuit's built-in revocation identifiers.** They change at every
  refresh, so a token's refreshes would survive its revocation.
- **The daemon mints scoped tokens itself, online.** ADR-0031 chose
  offline attenuation. Reading each block's times holds unseen tokens to
  the ceiling.
- **A ceiling measured from the present, with no issue time.** A token
  made too long would be refused for a while and then accepted.
- **The refresh window in `fq.toml`.** That is two places to set it, and
  no client can check it against the daemon's lifetimes.
- **Re-pairing the daemon container's client by hand after the
  upgrade.** Until someone did, the health check would fail and the
  unattended backup and deploy would defer, after a deploy that had
  reported success.
- **Dropping `FQ_EDGE_TOKEN` for the token file.** It would break the
  dogfood stack's dashboard secrets and compose service, the dashboard's
  own tests and README, and every dashboard set up from v0.0.1.
- **A dashboard that refuses to start without a usable token.** An
  unattended deploy rolls back a service that exits, every hour.
- **Refreshing the dashboard's token in memory only.** A restart brings
  back an expired seed. This stays only as the fallback without a file.
- **Two schema steps, one per table.** That is two steps a rollback
  cannot cross ([#752](https://github.com/bricef/factor-q/issues/752))
  instead of one.
- **Carrying revocations with `fq`, over the edge, after the restore.**
  The restored daemon would serve without them until the import.
- **Turning expiry off with a lifetime of zero.** A zero that means
  "forever" is a trap in a duration. A named switch can be warned about.
