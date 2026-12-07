# ADR-0039: Edge tokens expire, refresh themselves while in use, and can be revoked

## Status

Draft — proposed 2026-12-07. Refines
[ADR-0031](../accepted/0031-daemon-cli-split.md), Appendix A: the
capability tokens it chose stay as they are, and they gain an expiry, a
refresh and a revocation list, where Appendix A accepted expiry caveats
and root-key rotation as the only answers to revocation. For edge
tokens, it answers the rotation half of the open question ADR-0031
deferred ("secret bootstrap and rotation UX") and
[ADR-0006](../accepted/0006-registry-first-api.md) inherited. The
lifetimes, the client refresh, the settings, where revocations live and
what a restore must say were decided by the maintainer on
[#404](https://github.com/bricef/factor-q/issues/404) on 2026-12-07.
This record is the design that carries those decisions out.

## Context

Today an edge token never ends. `mint_token` writes a principal and its
grants and nothing else: no expiry, no id. `verify_token` checks the
signature and allows. The
[2026-07-25 cleanroom review](../../reviews/2026-07-25-factor-q-cleanroom-review.md)
(§3.4) set out what follows:

- The admin token the daemon writes to `<state>/edge/admin.token` on its
  first start is an all-authority bearer credential for as long as the
  identity exists.
- No token can be withdrawn. The only way is to rotate the identity
  (delete `<state>/edge/`), which also changes the certificate: every
  client re-pins, and every token dies, good or leaked.
- The daemon never learns which attenuated tokens exist.
  `fq token attenuate` makes them offline, by design.

On 2026-12-07 the maintainer decided, for the `v0.1.0` milestone:

- The admin token lives 30 days. The daemon mints a fresh one on the
  host before it expires, writes it to the same file, and never prints
  it. Attenuated (scoped) tokens live 24 hours by default, under a
  ceiling the daemon enforces.
- A client whose token has 7 days or less to live gets a fresh one from
  the daemon, without the operator doing anything, and keeps using it.
- Every threshold is configurable, and a setting disables expiry
  altogether, for tests, CI and the like.
- Revocations live in the control-plane store, and nowhere else.
- Restoring a backup says plainly that it loses every revocation made
  after the backup was taken; where possible, a command carries the
  current revocations across.

What the design works with:

- Two binaries, two configuration files. `fqd.toml` is the daemon's;
  `fq.toml` is the client's, optional and per project. The issue asked
  for the lifetimes in `fq.toml` before the split gave each binary its
  own file.
- Two clients of the edge. `fq` keeps one pairing per daemon in
  `connections.toml` and connects once per command; the pairing inside
  the daemon's own container is what its health check, the unattended
  backup and the unattended deploy use. `fq-dashboard` takes its token
  from its environment and dials the daemon afresh for every page.
- The edge authenticates beneath the RPC contract (ADR-0031): TLS, then
  the client's token, then one status byte. A command answers with a
  receipt, never with state (ADR-0006, D3). A handler is told the
  caller's principal, never given the token.
- `fq-edge` links no SQL. The control-plane store belongs to `fqd`.
- The dogfood instance deploys `main` every hour, so a schema step runs
  unattended on its live store within the hour after it merges
  ([#1150](https://github.com/bricef/factor-q/issues/1150)).
- The project is pre-alpha: no back-compatibility shims and no
  transition scaffolding.
- [#362](https://github.com/bricef/factor-q/issues/362) moved the edge
  identity (certificate, root key, `admin.token`) from the cache
  directory to the state directory. The stores stayed under the cache
  directory, the control-plane store among them.

## Decision

### 1. Every block of a token carries an id, an issue time and an expiry

Every block of an edge token carries:

- `token_id`: 128 random bits, in hex. The daemon draws one when it
  mints a token; `fq token attenuate` draws one for each block it
  appends. This is the token's revocation id.
- `issued_at` and `expires`: two instants. The expiry is also written
  as a biscuit check on time, `check if time($t), $t < <expires>`, so
  biscuit itself refuses the block once the daemon gives it a later
  time.

The authority block, signed with the daemon's root key, carries the
principal and the grants as it does today. An attenuation block carries
its narrowing as facts, an optional label for display, and only the
checks that those facts determine:

```text
authority block (minted by the daemon):
  token_id("3f9a1c2e…"); principal("admin"); grant("*", "*");
  issued_at(2026-12-07T10:00:00Z); expires(2027-01-06T10:00:00Z);
  check if time($t), $t < 2027-01-06T10:00:00Z;

attenuation block (appended offline by `fq token attenuate`):
  token_id("8b20d4aa…"); label("dashboard");
  narrow("read", "agent"); narrow("read", "cost"); …
  issued_at(2026-12-07T10:05:00Z); expires(2026-12-08T10:05:00Z);
  check if operation($ov, $od), narrow($v, $d),
      ($v == "*" || $v == $ov), ($d == "*" || $d == $od);
  check if time($t), $t < 2026-12-08T10:05:00Z;
```

The daemon reads every block as data. A token with a block in any other
form is not recognised: an unknown fact or rule, a check that does not
match its block's facts, a third-party block. This form is what lets the
daemon read an attenuation it has never seen, hold it to the ceiling,
list it, and rebuild it on refresh. A label is validated before it
reaches datalog, as grant segments are today.

Ids are stable. A refresh keeps every block's id (§5). A token's ids are
the ids of all its blocks, so a token attenuated from another carries
the other's id as well. That is what makes revoking a token revoke
everything attenuated from it (§6).

### 2. What the daemon checks

When a client connects, `verify_token` refuses the token, and says why,
if any of these holds:

1. Its signature chain does not verify under the root key: *not
   recognised*.
2. A block is not in the form of §1. While expiry is on, that includes a
   block without its times: *not recognised*.
3. Its expiry, the earliest of its blocks' expiries, has passed by the
   daemon's clock: *expired*.
4. An attenuation block's `expires` minus its `issued_at` is longer than
   the ceiling, `scoped_max_lifetime`, or its `issued_at` is more than
   `clock_skew` ahead of the daemon's clock: *refused*, naming the
   limit.
5. One of its ids is on the revocation list: *revoked*.

On every request after that, the daemon checks again. The request's
authorisation gives biscuit the current time, so an expired token fails
its own checks, and the token's ids are looked up in the list, so a
revocation reaches connections that are already open. A long-lived
connection whose token expires gets *expired* on its next request, and
its client reconnects with the token it now holds.

The daemon's clock is the only clock that decides expiry. Every time the
daemon writes comes from it. A client's clock matters only when
`fq token attenuate` writes an issue time, so the skew tolerance applies
there and nowhere else. A client clock that runs behind makes its token
live a little less; one that runs ahead makes it live up to `clock_skew`
longer than the lifetime it was made with.

`fqd` hands the edge the revocation lookup. `fq-edge` stays free of SQL.

### 3. Lifetimes and their settings

Every duration takes the form `[events] max_age` already uses: days,
hours, minutes or seconds (`"30d"`, `"24h"`, `"90m"`, `"30s"`).

In `fqd.toml`, a new table, `[edge.tokens]`:

| Key | Default | What it sets |
|---|---|---|
| `expiry` | `true` | `false` turns expiry off altogether (below). |
| `admin_lifetime` | `"30d"` | How long an admin token lives: the one in the host file, and every refresh of an admin token. |
| `admin_renew_before` | `"7d"` | The daemon writes a fresh admin token to the host file when the one there has this long or less to live. |
| `scoped_max_lifetime` | `"7d"` | The ceiling: the longest an attenuation block may live, its `expires` minus its `issued_at`. |
| `refresh_window` | `"7d"` | A client is handed a fresh token when its own has this long or less to live, or half its lifetime if that is shorter. |
| `clock_skew` | `"5m"` | How far ahead of the daemon's clock an attenuation's issue time may be. |

In `fq.toml`, a new table, `[token]`:

| Key | Default | What it sets |
|---|---|---|
| `scoped_lifetime` | `"24h"` | The lifetime `fq token attenuate` gives a block when `--lifetime` is not passed. |

The daemon refuses to start, naming the keys, when a duration is not
positive, when `admin_renew_before` or `refresh_window` is not shorter
than `admin_lifetime`, or when `clock_skew` is not shorter than
`scoped_max_lifetime`.

Each setting lives with the binary that uses it. The daemon mints the
admin token and enforces the ceiling, so those are in `fqd.toml`, as
configuration rather than code
([design principle 8](../../design/committed/design-principles.md)).
`fq token attenuate` works offline, with no daemon to ask, so the
default lifetime it writes is the client's, in `fq.toml`; the ceiling is
what the daemon will accept. The refresh window is the daemon's, because
the daemon tells each client when to refresh (§5): one setting then
governs `fq` and the dashboard, which reads no `fq.toml`, and the daemon
can check it against the lifetimes it mints.

The half-lifetime rule is there for short tokens. A 24-hour token always
has less than 7 days to live, so the window alone would hand the
dashboard a new token on every connection. A token's lifetime here runs
from the issue to the expiry of the block that expires first. For an
admin token the two rules agree: 7 days is shorter than half of 30.

The ceiling defaults to 7 days, not 24 hours, so that an operator can
give a client that may sit idle (a dashboard over a weekend) a longer
life, while an attenuation that leaks and is never used still dies
within a week.

**Turning expiry off.** `expiry = false` in `[edge.tokens]`, for tests
and CI. The daemon then mints tokens with no times and no time check,
accepts tokens without them, enforces no ceiling, hands out no refresh,
and does not renew the host file. An expiry that a token does carry
still holds, and ids and revocation work as before. At start the daemon
says so in its banner and logs it at WARN:

```text
edge: TOKEN EXPIRY IS OFF ([edge.tokens] expiry = false): tokens this daemon mints never expire. For tests and CI only.
```

Turning expiry back on makes every token minted while it was off *not
recognised*, since it carries no expiry; its clients re-pair.

### 4. The admin token on the host

`<state>/edge/admin.token` stays where it is: one line, mode 0600, never
printed. The daemon keeps the token in it usable. At start, and then
once an hour, it reads the token in the file, and:

- if that token has `admin_renew_before` or less to live, or has
  expired, the daemon writes a refresh of it: the same id, principal and
  grants, newly issued, living `admin_lifetime`;
- if the file is missing or unreadable, or its token is not recognised
  or is revoked, the daemon mints a new admin token, with a new id.

It writes a temporary file beside the old one, created 0600, flushes it
to disk, and renames it over the old one, so a reader sees the old token
or the new one and never part of either. It logs the path and the new
expiry, never the token. A write that fails is logged and tried again at
the next check; the daemon keeps serving.

A client whose token has expired re-pairs from that file. The pin stored
for the address is kept:

```sh
fq connect <addr> --token "$(cat <state>/edge/admin.token)"
```

On the dogfood stack the file is read with
`docker compose exec fqd cat /var/lib/factor-q/state/edge/admin.token`.

Every copy of the admin token shares one id: the file's, and each
client's paired from it. Revoking that id revokes them all, and the
daemon then writes a new admin token, with a new id, to the file at
once (§6).

### 5. Clients refresh their own tokens

The refresh is part of the connection preamble, beneath the RPC
contract, and not a registry operation (see Alternatives). It works like
this:

- The client's preamble carries its token and one flag: *I can store a
  refreshed token*. `fq` always sets it. The dashboard sets it when its
  token file is writable.
- When the daemon accepts the token, its answer carries the token's
  expiry. If the client set the flag and the token is due (§3), the
  answer also carries a refreshed token and its expiry.
- When the daemon refuses the token, its answer carries the reason
  (§2) and a one-line message for the client to print.

Who may refresh: any client whose token passes §2, and only that token.
The client names no token but the one it presents, so there is nothing
else it can ask for. An expired or revoked token is refused before any
refresh.

What comes back is the presented token, rebuilt by the daemon block for
block. The authority block keeps its id, principal and grants, and is
signed again, issued now, living `admin_lifetime`. Each attenuation
block keeps its id, narrowing and label, issued now, living the lifetime
it was made with (its `expires` minus its `issued_at`, as presented).
The refreshed token has the same authority as the old one and never
more, and an attenuated token stays attenuated and under the ceiling.
The daemon logs every refresh with the token's ids and the peer's
address.

The old token stays valid until its own expiry; a refresh never revokes
it. One token is often held by several clients: the admin token by the
host file, the operator's laptop and the daemon container's own `fq`; a
dashboard's token by a second dashboard. Revoking on refresh would cut
every other holder off at the first one's refresh. Because every copy
shares its ids, revoking the token still reaches all of them (§6).

A client stores the refreshed token so that an interrupted write never
loses the one that works:

- `fq` writes `connections.toml` as it does today, under its lock, to a
  temporary file created 0600 and renamed over the old one, and now
  flushes the file to disk before the rename. It replaces the stored
  token only if the store still holds the token it presented, so a
  refresh never undoes a concurrent `fq connect`. The command carries on
  over the connection it has. A refresh that cannot be stored is a
  warning on stderr, and the command still runs, since the old token is
  still valid.
- `fq-dashboard` reads its token from a file it owns
  (`--edge-token-file`, `FQ_EDGE_TOKEN_FILE`), in a directory it can
  write, and stores a refresh the same way: temporary file, flush,
  rename. It refreshes once at a time, however many page requests find
  the token due together. `FQ_EDGE_TOKEN` and `--edge-token` go: a token
  in the environment cannot be replaced, and a dashboard restarted after
  its token's lifetime would come back with an expired one.

Every `fq` pairing refreshes this way, the one inside the daemon's
container too. Its health check connects every 30 seconds, so it is
never idle long enough to expire.

### 6. Revocation

**The list.** The control-plane store gains two tables:

- `edge_token_revocation`, the revocation list: an id, when it was
  revoked, and the id of the token that revoked it. A row is never
  changed or deleted.
- `edge_token`, the register: one row per id the daemon has minted or
  seen, with its parent's id, its kind (`admin` or `attenuated`), its
  label, its grants or narrowing, its issue time, the latest expiry the
  daemon knows for it, and when the daemon first saw it.

The schema step that adds them creates tables and reads or changes no
existing row. It is safe to run unattended at a daemon's start
([#1150](https://github.com/bricef/factor-q/issues/1150)), it has
nothing to record ([#1151](https://github.com/bricef/factor-q/issues/1151)),
and it runs inside the ladder's single transaction like every rung.

The daemon writes a register row when it mints a token, updates its
expiry when it refreshes one, and adds every id of a presented token
that it has not seen before. A presented token names every block in its
chain, so an attenuation the daemon only ever sees inside a later one is
registered too. An attenuated token that is never presented is not in
the register. Revoking its parent covers it all the same, and revoking
it directly needs its id (below).

**What is checked**: rule 5 of §2, when the token is presented and on
every request.

**The operations** are a `token` domain on the registry (ADR-0006):

- `token.list` and `token.get`: the register, with each id's status.
  They are generic reads, so they need `read:token`.
- `token.revoke`: a command that needs `grant:token`, the verb fq-store's
  gate also asks of a revoker. It takes an id, records the revocation
  (an id the daemon has never seen is recorded too), and answers with a
  receipt naming the token. The admin token holds `grant:token`; an
  attenuation holds it only if its narrowing kept it.

**The commands.** `fq token list` (with `--json`, as everywhere):

```text
ID            KIND        LABEL      GRANTS                         PARENT        EXPIRES            STATUS
3f9a1c2e70b1  admin       -          *:*                            -             2027-01-06 10:00Z  live (this client)
8b20d4aa915c  attenuated  dashboard  read:agent read:control +5     3f9a1c2e70b1  2026-12-08 09:12Z  live
c1e07f550d2e  attenuated  ci         read:event                     3f9a1c2e70b1  2026-12-05 14:00Z  expired
71d2b9e04a6f  attenuated  -          read:*                         3f9a1c2e70b1  2026-12-09 08:00Z  revoked 2026-12-07 11:02Z by 3f9a1c2e70b1
Attenuated tokens appear once the daemon has seen them presented.
```

`fq token revoke <id>` takes a full id, or a prefix of at least eight
characters that names one id the daemon knows; a full id it does not
know is recorded as given. `fq token revoke --token -` reads a token on
stdin, which keeps it out of the shell's history, and revokes that
token's own id, the id of its last block:

```text
revoked 8b20d4aa915c (attenuated, "dashboard": read:agent read:control read:cost read:event read:invocation read:operator_signal read:turn)
and every token attenuated from it: none that the daemon has seen
```

Revoking the admin token:

```text
revoked 3f9a1c2e70b1 (admin: *:*) and every token attenuated from it, 2 that the daemon has seen:
  8b20d4aa915c  attenuated  dashboard
  c1e07f550d2e  attenuated  ci
The admin token on the daemon's host was one of them: the daemon wrote a new one to <state>/edge/admin.token.
Re-pair every client from it, this one included.
```

When the id is one that the caller's own token carries, `fq` asks for
confirmation at a terminal and requires `--yes` from a script, since the
command cuts its own client off.

A revocation takes effect at the next request on every connection. It
cannot be undone. A token revoked by mistake is replaced with a new one.

### 7. Restore

A backup holds the control-plane store as it was when the backup was
taken. Restoring it brings back that revocation list, so a token revoked
after the backup was taken works again. The restore says so before it
acts, and carries the current revocations across.

Two `fqd` subcommands do the carrying, run while the daemon is stopped.
They belong to `fqd` because the store is `fqd`'s: `fq` links no SQL,
and during a restore there is no daemon to ask.

- `fqd revocations export <file>` opens the store named by `fqd.toml`
  read-only and writes its revocation list to the file as JSON: ids,
  times and revokers. An id is not a secret; no id authenticates.
- `fqd revocations import <file>` adds to the store every revocation in
  the file that the store does not hold. It only ever adds: revocations
  accumulate, and nothing un-revokes a token.

A bare `fqd` is still the daemon.

`restore.sh` uses them. Before it does anything else, it prints:

```text
restore: <set> was taken 2026-12-01T03:30:00Z.
restore: a restore loses every token revocation made after its backup was taken: a token revoked since 2026-12-01T03:30:00Z works again once this backup is back. This restore carries the current revocations across: it exports them from the live store before replacing it, and imports them into the restored store before the stack comes up.
```

With the stack down, it exports the list on the build the live store
belongs to (the tag `.env` names before the restore), restores the
volumes, and imports the list on the build the stack will come up on, so
neither step opens a store that a newer build wrote. Only then does it
bring the stack up, so the daemon never serves the restored store
without the carried revocations:

```text
restore: exported 4 revocations from the live store
restore: imported 4 revocations into the restored store (1 was not in the backup)
```

With no live store to read, as on a fresh host or after losing one:

```text
restore: there is no live control-plane store here, so no revocation can be carried: every revocation made after 2026-12-01T03:30:00Z is lost. Revoke those tokens again (fq token revoke), or rotate the edge identity if you cannot tell which they were.
```

A live store whose list cannot be read stops the restore before
anything changes. `--lose-revocations` restores without them, once the
operator has been told what that loses.

### 8. Tokens minted before this change

They carry no id and no expiry, so §2 refuses them as *not recognised*.
No shim reads them. On the first start of a build with this change:

- the daemon finds the token in the host file not recognised, and writes
  a new admin token, with a new id, in its place (§4);
- every `fq` pairing is refused, with a message that says to re-pair
  from the host file;
- the dashboard's token is refused.

The operator re-pairs each `fq` with
`fq connect <addr> --token "$(cat <state>/edge/admin.token)"`, the
daemon container's own pairing first: until it is re-paired, its health
check fails, and the unattended backup and deploy, which ask the daemon
through that pairing, defer. The operator then attenuates a new token
into the dashboard's token file.

The preamble's answer changes shape (§5), so an `fq` and an `fqd` on
either side of this change cannot talk to each other. Both are upgraded
together.

### 9. What this decision does not cover

- **Where the stores live.** The revocation list sits in the
  control-plane store, which is under `[cache] directory`;
  [#362](https://github.com/bricef/factor-q/issues/362) moved the
  identity and not the stores. The list has that store's durability.
  A cleaner that empties the cache directory loses the revocations along
  with the archive and the trigger claims, and an operator who backs up
  only `<state>/edge/` keeps the identity without its revocations. The
  dogfood backup copies both.
- **A rollback across this change.** Its schema rung and its token form
  make it one-way. A build from before it refuses the migrated store
  ([#752](https://github.com/bricef/factor-q/issues/752)) and every
  token this build mints, since it gives the expiry check no time. The
  way back is the backup taken before the upgrade.
- **Per-client tokens at pairing.** `fq connect` stores the token it is
  given, and does not exchange it for one of its own. A client that must
  be revocable on its own gets an attenuation, which has its own id.
- **Rotating the root key or the certificate.** It is still deleting
  `<state>/edge/` and restarting.
- **fq-store's grant tokens**, which have their own expiry and their own
  grant revocation.
- **mTLS.** ADR-0031's deferral stands.
- **Comparing the pinned fingerprint in constant time**, which
  [#404](https://github.com/bricef/factor-q/issues/404) also asks for. It is a fix, not a decision.
- **Pruning the register or the list.** Both grow by a row per token,
  and neither is swept.

## Consequences

- A leaked token that is never used dies at its expiry: 30 days for the
  admin token, its own lifetime for an attenuation. A token in use
  refreshes itself, whoever holds it. Revocation is what stops a token
  in use.
- A client idle past its token's expiry has to re-pair: a laptop unused
  for a month, a dashboard down for longer than its token's lifetime. An
  attenuation for a client that may sit idle can be given a longer life,
  up to the ceiling.
- Revoking the admin token cuts off every client paired from it, every
  attenuation of it (the dashboard's), and the copy in the host file.
  The daemon writes a new one, and every client re-pairs.
- The register lists only the attenuations the daemon has seen
  presented.
- The daemon reads the revocation list on every request, which is a
  store read per request.
- Expiry follows the daemon's clock: a clock that jumps forward expires
  tokens early, and one that jumps back extends them.
- Each refresh leaves one more valid copy of a token until the older
  copy expires, so a holder has at most a few valid copies at a time.
- `fqd` takes subcommands for the first time.
- Attenuation is limited to the form `fq-edge` writes. Biscuit tooling
  that appends a block of another form makes a token the daemon
  refuses.
- The dogfood stack changes. The dashboard's token moves from
  `.secrets/dashboard.env` to a file in a directory the dashboard can
  write. The README's pairing, dashboard and restore sections change, and
  `restore.sh` prints the warning and carries the revocations.

## Alternatives considered

- **Refresh as a registry command, `token.refresh`.** A command answers
  with a receipt and never with state (ADR-0006, D3), and every
  operation declares an authority, where a refresh has to be open to
  every valid token, read-only ones included. Refreshing is
  authentication, which ADR-0031 puts beneath the contract. In the
  preamble it costs no round trip, and needs an exception to neither
  rule.
- **A refresh revokes the token it replaces.** It would cut off every
  other holder of a shared token at the first holder's refresh, and two
  `fq` processes refreshing at once would revoke each other's tokens.
- **A new id at every refresh, with the lineage kept in the store.**
  Revoking an id would then mean walking its lineage. Ids that survive a
  refresh reach every copy from the token alone.
- **Biscuit's built-in revocation identifiers.** They come for free, but
  they change at every refresh, so revoking a token would leave its
  refreshes alive.
- **The daemon mints scoped tokens itself, online, and so sets every
  expiry.** ADR-0031 Appendix A chose offline attenuation. Keeping it
  means holding tokens the daemon never saw to the ceiling, which reading
  each block's times does.
- **A ceiling measured from the present, with no issue time** ("expires
  no later than the ceiling from now"). A token made with too long a
  life would be refused for a while and then accepted. With the issue
  time it is refused for its whole life, and the message says why.
- **The refresh window in `fq.toml`.** That is two places to set it, as
  the dashboard reads no `fq.toml`, and a client cannot check it against
  the lifetimes the daemon mints. The daemon knows both.
- **Keeping `FQ_EDGE_TOKEN` and refreshing in memory.** A restart brings
  back the original token, expired once its lifetime has passed.
- **Carrying revocations with `fq`, over the edge, after the restore.**
  The restored daemon would serve without them until the import, and the
  pairing `fq` needs may be one the restore has just brought back
  expired. The `fqd` subcommands run while the stack is down.
- **Turning expiry off with a lifetime of zero.** A zero that means
  "forever" is a trap in a duration. A named switch can be warned about
  by name.
