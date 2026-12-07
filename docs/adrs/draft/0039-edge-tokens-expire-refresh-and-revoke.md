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
This record is the design that carries those decisions out. Four
choices in it were not part of those decisions; each is marked
*Proposed* where it appears, for the maintainer to confirm or reverse
at acceptance.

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

On 2026-12-07 the maintainer decided:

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
  `connections.toml` and connects once per command. `fq-dashboard` takes
  its token from its environment, refuses to start without one, and
  dials the daemon afresh for every page.
- On the dogfood stack, the daemon's container carries its own `fq`,
  which shares the daemon's volume. The container's health check, the
  unattended backup and the unattended deploy ask the daemon through
  that client, and a deploy reports success without waiting for the
  daemon's health. A client that loses its token there stops backups and
  deploys, and nothing says why.
- The edge authenticates beneath the RPC contract (ADR-0031): TLS, then
  the client's token, then one status byte. A command answers with a
  receipt, never with state (ADR-0006, D3), and declares the authority
  it needs. A handler is told the caller's principal, never given the
  token.
- `fq-edge` links no SQL. The control-plane store belongs to `fqd`.
- The dogfood instance deploys `main` every hour, so a schema step runs
  unattended on its live store within the hour after it merges
  ([#1150](https://github.com/bricef/factor-q/issues/1150)), and a
  rollback cannot cross one
  ([#752](https://github.com/bricef/factor-q/issues/752)).
- The project is pre-alpha: no back-compatibility shims and no
  transition scaffolding.
- [#362](https://github.com/bricef/factor-q/issues/362) moved the edge
  identity (certificate, root key, `admin.token`) from the cache
  directory to the state directory. The stores stayed under the cache
  directory, the control-plane store among them.
- [#545](https://github.com/bricef/factor-q/issues/545) put the admin
  token in a 0600 file instead of on stdout, and left a rule in place: a
  daemon that loaded its identity never mints a second admin token.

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

With expiry off (§3), blocks carry no times and no time check, and
everything else is the same.

The daemon reads every block as data. A token with a block in any other
form is not recognised: an unknown fact or rule, a check that does not
match its block's facts, a third-party block. This form is what lets the
daemon read an attenuation it has never seen, hold it to the ceiling,
list it, and rebuild it on refresh. A label is validated before it
reaches datalog, as grant segments are today.

Ids are stable, and they are distinct. A refresh keeps every block's id
(§5). Each block's id is drawn fresh when the block is made, so no two
blocks of a token share one. A token's ids are the ids of all its
blocks, so a token attenuated from another carries the other's id as
well; that is what makes revoking a token revoke everything attenuated
from it (§7). A block that reused its parent's id would make revoking
the narrower token revoke the broader one, so a token whose ids repeat
is not recognised (§2).

### 2. What the daemon checks

When a client connects, `verify_token` refuses the token, and says why,
if any of these holds:

1. Its signature chain does not verify under the root key: *not
   recognised*.
2. A block is not in the form of §1, two of its blocks share an id, or
   one of its ids is in the register (§7) under a different parent.
   While expiry is on, a block without its times is not in the form
   either: *not recognised*.
3. Its expiry, the earliest of its blocks' expiries, has passed by the
   daemon's clock: *expired*.
4. While expiry is on, an attenuation block's `expires` minus its
   `issued_at` is longer than the ceiling, `scoped_max_lifetime`, or its
   `issued_at` is more than `clock_skew` ahead of the daemon's clock:
   *refused*, naming the limit.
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
| `admin_renew_before` | `"7d"` | The daemon renews the host file's admin token when it has this long or less to live. |
| `scoped_max_lifetime` | `"7d"` | The ceiling: the longest an attenuation block may live, its `expires` minus its `issued_at`. |
| `refresh_window` | `"7d"` | A client is handed a fresh token when its own has this long or less to live, or half its lifetime if that is shorter. |
| `clock_skew` | `"5m"` | How far ahead of the daemon's clock an attenuation's issue time may be. |

In `fq.toml`, a new table, `[token]`:

| Key | Default | What it sets |
|---|---|---|
| `scoped_lifetime` | `"24h"` | The lifetime `fq token attenuate` gives a block when `--lifetime` is not passed. |

While expiry is on, the daemon refuses to start, naming the keys, when
a duration is not positive, when `admin_renew_before` is shorter than
the hourly check of §4, when `admin_renew_before` or `refresh_window` is
not shorter than `admin_lifetime`, or when `clock_skew` is not shorter
than `scoped_max_lifetime`.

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

*Proposed: the ceiling bounds each token's own lifetime, and nothing
bounds a chain of refreshes.* A token may be refreshed for as long as it
is in use and not revoked; revocation is what stops it. That is the
point of a refresh that needs no operator. The ceiling defaults to 7
days, not 24 hours, so that an operator can give a client that may sit
idle (a dashboard over a weekend) a longer life, while an attenuation
that leaks and is never used still dies within a week.

**Turning expiry off.** `expiry = false` in `[edge.tokens]`, for tests
and CI, turns expiry off altogether:

- The daemon mints every token, the host file's included, with no times
  and no time check.
- `fq token attenuate` writes no times when the token it attenuates
  carries none. That is how a client working offline learns the
  setting: from the token it narrows. Given `--lifetime` for such a
  token, it says that it ignored it.
- The daemon accepts tokens with or without times, and holds none to
  the ceiling or the skew. A token that carries times is due at once: on
  its next connection its client is handed the same token rebuilt
  without them (§5), and the hourly check rewrites the host file's in
  the same way (§4). An expiry a token still carries holds until then.
- `admin_lifetime`, `admin_renew_before`, `scoped_max_lifetime`,
  `refresh_window` and `clock_skew` are ignored. Each one set in the
  file gets a WARN line at start that names it.
- Ids, the register and revocation work as before.

At start the daemon says that expiry is off, in its banner and at WARN:

```text
edge: TOKEN EXPIRY IS OFF ([edge.tokens] expiry = false): tokens this daemon mints never expire. For tests and CI only.
```

Turning expiry back on makes every token without times *not
recognised*. The daemon replaces the host file's (§4), and clients
re-pair as §9 describes.

### 4. The admin token on the host

`<state>/edge/admin.token` stays where it is: one line, mode 0600, never
printed. The daemon keeps the token in it usable. At start, and then
once an hour, it reads the token in the file:

- If the token is valid and has `admin_renew_before` or less to live,
  or, with expiry off, carries times, the daemon renews it: the same id,
  principal and grants, newly issued under the current settings.
- *Proposed:* if the file is missing or unreadable, or its token is not
  recognised, has expired or is revoked, the daemon mints a new admin
  token with a new id, writes it, and logs a WARN that names the reason.
  This reverses the rule [#545](https://github.com/bricef/factor-q/issues/545) left in place, that a daemon which loaded
  its identity never mints a second admin token. It is what lets every
  client on the host recover by itself (§6), and it is how an operator
  rotates the admin token: revoking its id kills every copy, and the
  daemon writes a new one at once (§7). Deleting the file makes a new
  one at the next check and leaves the old one's copies valid until
  they expire or are revoked.

It writes a temporary file beside the old one, created 0600, flushes it
to disk, and renames it over the old one, so a reader sees the old token
or the new one and never part of either. It logs the path and the new
expiry, never the token. A write that fails is logged and tried again at
the next check; the daemon keeps serving.

Every copy of the admin token shares one id: the file's, and each
client's paired from it. A client whose copy has expired re-pairs from
the file with `fq connect`, keeping the pin it has stored; a client on
the daemon's own host does it by itself (§6).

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
With expiry off, the blocks come back without times. The refreshed token
has the same authority as the old one and never more, and an attenuated
token stays attenuated and under the ceiling. The daemon logs every
refresh with the token's ids and the peer's address.

The old token stays valid until its own expiry; a refresh never revokes
it. One token is often held by several clients: the admin token by the
host file, the operator's laptop and the daemon container's own `fq`; a
dashboard's token by a second dashboard. Revoking on refresh would cut
every other holder off at the first one's refresh. Because every copy
shares its ids, revoking the token still reaches all of them (§7).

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
- `fq-dashboard` keeps its live token in a file it owns, in a directory
  it can write (`--edge-token-file`, `FQ_EDGE_TOKEN_FILE`), and stores a
  refresh there the same way: temporary file, flush, rename. It
  refreshes once at a time, however many page requests find the token
  due together.

`FQ_EDGE_TOKEN` stays, as the dashboard's seed. Whenever the file holds
no token the daemon accepts, the dashboard presents the seed, and writes
it to the file once the daemon accepts it. An operator gives the
dashboard a new token as today, through its environment. Without a token
file, the dashboard keeps a refresh in memory only, and says at start
that a restart after its token's lifetime will need a new seed.

A dashboard with no usable token, because none is set or the daemon
refuses every one it has, stays up. Each page says it is not paired,
gives the daemon's reason, and shows the `fq token attenuate` command
that mints a token for it; its liveness probe still answers. While it is
not paired it reads its file again on every request, so a token written
there takes effect at once.

### 6. A client on the daemon's own host pairs itself

`fq` finds the daemon's state directory the way the daemon finds it from
its environment: `FQ_STATE_DIR`, else `$XDG_STATE_HOME/factor-q`, else
`~/.local/state/factor-q`. `fq` reads no `fqd.toml`, so a directory set
only by `[state] directory` there is not found. When `fq` can read
`edge/admin.token` and `edge/fingerprint` in that directory, and it has
no pairing for the address it is about to use, or the daemon refuses
the token it has stored, it pairs itself. It dials the address pinned to
the fingerprint in the file, presents the token in the file, stores the
pairing once the daemon accepts it, and says so on stderr.

The pin is what makes this safe: the token goes only to a daemon that
holds that identity's key. A pin already stored for the address that
differs from the file's fingerprint stops it, since that address is
another daemon, and `fq` says so instead of pairing.

The daemon container's own `fq` is such a client: it shares the
daemon's volume, and `FQ_STATE_DIR` points into it. It recovers by
itself from whatever left its token unusable: tokens in the old form
after the upgrade, a revoked admin id, an old backup restored, expiry
turned off and then on. In each case the daemon has already written a
usable token to the file (§4), and the client takes it. The health
check, the unattended backup and the unattended deploy ask the daemon
through this client, so none of them waits for a person.

A client on another machine, or one that cannot read the daemon's
files, re-pairs by hand.

### 7. Revocation

**The list.** The control-plane store gains two tables:

- `edge_token_revocation`, the revocation list: an id, when it was
  revoked, and the id of the token that revoked it. A row is never
  changed or deleted.
- `edge_token`, the register: one row per id the daemon has minted or
  seen, with its parent's id, its kind (`admin` or `attenuated`), its
  label, its grants or narrowing, its issue time, the latest expiry the
  daemon knows for it, and when the daemon first saw it.

One schema step adds both. It creates tables and reads or changes no
existing row, so it is safe to run unattended at a daemon's start
([#1150](https://github.com/bricef/factor-q/issues/1150)), and it has nothing to record
([#1151](https://github.com/bricef/factor-q/issues/1151)). One step
rather than two gives a rollback one step it cannot cross ([#752](https://github.com/bricef/factor-q/issues/752)) instead
of two.

The daemon writes a register row when it mints a token, updates its
expiry when it refreshes one, and adds every id of a presented token
that it has not seen before. A presented token names every block in its
chain, so an attenuation the daemon only ever sees inside a later one is
registered too. An attenuated token that is never presented is not in
the register. Revoking its parent covers it all the same.

**What is checked**: rule 5 of §2, when the token is presented and on
every request.

**The operations** are a `token` domain on the registry (ADR-0006):

- `token.list` and `token.get`: the register, with each id's status.
  They are generic reads, so they need `read:token`.
- `token.revoke`: a command that needs `grant:token`, the verb fq-store's
  gate also asks of a revoker. It takes an id, or a token whose own id
  it revokes, records the revocation, and answers with a receipt naming
  the token.

*Proposed: who may revoke what.* A token that holds `grant:token` may
revoke its own id, and any id attenuated from it: the register shows
the descent, or the token given to `token.revoke` proves it. It may
never revoke an id above its own in its chain, so a narrowed token
cannot cut off the token it came from. Only an admin token, the
authority block alone with no attenuation, may revoke any id, one the
daemon has never seen included. A token without `grant:token` cannot
revoke, not even itself, because a command declares the authority it
needs; the operator revokes it with a token that holds that authority.

*Proposed: a revocation is also an event.* Each one is recorded as a
`token.revoked` event (the id, the id of the token that revoked it, the
time), so the audit trail holds it as it holds every other operator
action. The daemon never reads the list back from events; the list
itself lives in the control-plane store only.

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
know is recorded as given, by an admin token. `fq token revoke --token -`
reads a token on stdin, which keeps it out of the shell's history, and
sends it, so the daemon can check its signature and register its chain.
It revokes that token's own id, the id of its last block, and never an
ancestor's: revoking a leaked dashboard token must not revoke the admin
token it came from.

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
Clients on the daemon's host pair again by themselves; re-pair the others from it, this one included.
```

When the id is one that the caller's own token carries, `fq` asks for
confirmation at a terminal and requires `--yes` from a script, since the
command cuts its own client off.

A revocation takes effect at the next request on every connection. It
cannot be undone. A token revoked by mistake is replaced with a new one.

**A list that vanishes says so.** When the daemon opens a control-plane
store that it has just created, under an edge identity it loaded rather
than minted, every revocation made under that identity is gone: the
cache directory was emptied, or the store was deleted. The daemon says
so at start, in its banner and at WARN, and raises an operator alert,
`edge.revocations_lost`, so that the warning outlives the container's
log:

```text
edge: the control-plane store at <cache>/control-plane.db is new, but the edge identity at <state>/edge is not: every token revoked under this identity before now is accepted again. Restore the store from a backup, or rotate the identity.
```

### 8. Restore

A backup holds the control-plane store as it was when the backup was
taken. Restoring it brings back that revocation list, so a token revoked
after the backup was taken works again. The restore says so before it
acts, and carries the current revocations across when it can.

Two `fqd` subcommands do the carrying, run while the daemon is stopped.
They belong to `fqd` because the store is `fqd`'s: `fq` links no SQL,
and during a restore there is no daemon to ask.

- `fqd revocations export <file>` opens the store named by `fqd.toml`
  read-only and writes its revocation list to the file as JSON: ids,
  times and revokers, and the edge identity the list belongs to (its
  token root's public key). An id is not a secret; no id authenticates.
- `fqd revocations import <file>` adds to the store every revocation in
  the file that the store does not hold, if the file names the same
  edge identity as the state directory beside the store. It only ever
  adds: revocations accumulate, and nothing un-revokes a token.

A bare `fqd` is still the daemon.

`restore.sh` uses them. Before it does anything else, it prints:

```text
restore: <set> was taken 2026-12-01T03:30:00Z.
restore: a restore loses every token revocation made after its backup was taken: a token revoked since 2026-12-01T03:30:00Z works again once this backup is back, unless the current revocations are carried across.
```

Then, in order:

1. It takes the stack down and exports the list from the live store, on
   the build that store belongs to (the tag `.env` names before the
   restore). If the export fails, it brings the stack back up on the
   volumes it has not touched, and stops:

   ```text
   restore: could not read the live store's revocations (<the error>). Nothing was restored, and the stack is back up as it was. Run again with --lose-revocations to restore without carrying them.
   ```

   With `--lose-revocations` it goes on without them. With no live
   store at all, as on a fresh host or after losing one, there is
   nothing to export, and it says so:

   ```text
   restore: there is no live control-plane store here, so no revocation can be carried: every revocation made after 2026-12-01T03:30:00Z is lost. Revoke those tokens again (fq token revoke), or rotate the edge identity if you cannot tell which they were.
   ```

   Otherwise it says what it will carry:

   ```text
   restore: carrying 4 revocations across the restore
   ```

2. It restores the volumes.
3. It imports the list on the build the stack will come up on, so
   neither step opens a store that a newer build wrote. If the restored
   edge identity is not the one the list belongs to, the backup is of
   another instance: none of the live tokens verifies against it, so
   there is nothing to protect, and it carries nothing and says so. If
   that build predates this change, it cannot hold the list, and it
   says so.

   ```text
   restore: imported 4 revocations into the restored store (1 was not in the backup)
   ```

4. Only then does it bring the stack up, so the daemon never serves the
   restored store without the carried revocations.

A restore runs the `restore.sh` of the build `.env` names. The first one
across this change may therefore be a script from before it, which
prints no warning and carries nothing. That loses nothing a revocation
protects. If the live daemon predates this change, there is no list to
lose. If `.env` was set back to a build from before this change to
restore a backup from before it, the build it brings up gives the expiry
check no time, so it can use no token in the new form, revoked or not.

### 9. Tokens minted before this change

They carry no id and no expiry, and §2 refuses them as *not recognised*.
No shim reads or upgrades them, and a refresh cannot rebuild them. The
daemon replaces the host file's token with one in the new form (§4).
Clients on the daemon's host pair themselves again from it (§6). A
dashboard says it is not paired until it is given a new seed (§5). A
client on another machine re-pairs by hand.

The preamble's answer changes shape (§5), so an `fq` and an `fqd` from
either side of this change cannot talk to each other.

### 10. What this decision does not cover

- **Where the stores live.** The revocation list sits in the
  control-plane store, which is under `[cache] directory`; [#362](https://github.com/bricef/factor-q/issues/362) moved
  the identity and not the stores. The list has that store's durability.
  A cleaner that empties the cache directory loses the revocations,
  along with the archive and the trigger claims, and the daemon says so
  (§7). An operator who backs up only `<state>/edge/` keeps the identity
  without its revocations.
- **A rollback across this change.** Its schema step and its token form
  make it one-way. A build from before it refuses the migrated store
  ([#752](https://github.com/bricef/factor-q/issues/752)) and can use no token this build mints, since it gives the
  expiry check no time. The way back is the backup taken before the
  upgrade.
- **Per-client tokens at pairing.** `fq connect` stores the token it is
  given, and does not exchange it for one of its own. A client that must
  be revocable on its own gets an attenuation, which has its own id.
- **Rotating the root key or the certificate.** It is still deleting
  `<state>/edge/` and restarting.
- **fq-store's grant tokens**, which have their own expiry and their own
  grant revocation.
- **mTLS.** ADR-0031's deferral stands.
- **Comparing the pinned fingerprint in constant time**, which [#404](https://github.com/bricef/factor-q/issues/404) also
  asks for. It is a fix, not a decision.
- **Pruning the register or the list.** Both grow by a row per token,
  and neither is swept.

## Consequences

- A leaked token that is never used dies at its expiry: 30 days for the
  admin token, its own lifetime for an attenuation. A token in use
  refreshes itself, whoever holds it. Revocation is what stops a token
  in use.
- A client on another machine that sits idle past its token's expiry
  re-pairs by hand: a laptop unused for a month, say. Clients on the
  daemon's host never need a person to re-pair (§6), and a dashboard
  that loses its token says so and stays up (§5).
- Anyone who can read the daemon's state directory can pair as admin
  without being handed the token, as they always could by reading the
  file.
- Revoking the admin token cuts off every client paired from it, every
  attenuation of it (the dashboard's), and the copy in the host file.
  The daemon writes a new one, clients on its host pair again by
  themselves, and the others re-pair by hand.
- The register lists only the attenuations the daemon has seen
  presented.
- The daemon reads the revocation list on every request, which is a
  store read per request.
- Expiry follows the daemon's clock: a clock that jumps forward expires
  tokens early, and one that jumps back extends them.
- Each refresh leaves one more valid copy of a token until the older
  copy expires, so a holder has at most a few valid copies at a time.
- The dashboard's token file holds only a credential its seed or a new
  attenuation replaces, so a backup that leaves it out loses nothing
  that cannot be replaced.
- `fqd` takes subcommands for the first time.
- Attenuation is limited to the form `fq-edge` writes. Biscuit tooling
  that appends a block of another form makes a token the daemon
  refuses.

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
- **Re-pairing the daemon container's client by hand after the
  upgrade.** Until someone does, its health check fails and the
  unattended backup and deploy defer, while the deploy has reported
  success. Pairing from the files the client already shares with the
  daemon needs no one.
- **Dropping `FQ_EDGE_TOKEN` for the token file.** It would break the
  dogfood stack's dashboard secrets and compose service, the dashboard's
  own tests of its environment and its help text, its README, and every
  dashboard set up from v0.0.1. As the seed, it breaks none of them.
- **A dashboard that refuses to start without a usable token**, as it
  does today. An unattended deploy rolls back a service that exits, and
  would do so every hour. One that stays up and says it is not paired
  leaves the rest of the stack deployable.
- **Refreshing the dashboard's token in memory only.** A restart after
  the token's lifetime brings back an expired seed. That remains only
  the fallback when no token file is configured.
- **Two schema steps, one per table.** Each schema step is one a
  rollback cannot cross ([#752](https://github.com/bricef/factor-q/issues/752)); one step makes that one place instead of
  two.
- **Carrying revocations with `fq`, over the edge, after the restore.**
  The restored daemon would serve without them until the import, and the
  pairing `fq` needs may be one the restore has just brought back
  expired. The `fqd` subcommands run while the stack is down.
- **Turning expiry off with a lifetime of zero.** A zero that means
  "forever" is a trap in a duration. A named switch can be warned about
  by name.
