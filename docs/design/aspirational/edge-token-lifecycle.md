# Edge token lifecycle: the mechanism behind ADR-0039

## Status

Design ahead of
[ADR-0039](../../adrs/draft/0039-edge-tokens-expire-refresh-and-revoke.md),
which is a draft. Nothing here is built. Today an edge token carries no
id and no expiry, and the daemon never refreshes, renews or revokes
one. This note holds the mechanism. The ADR holds the decisions, and
where the two differ, the ADR wins.

## 1. The token form

Every block carries an id, an issue time and an expiry; the expiry is
written again as a check on time. An attenuation block carries its
narrowing as `narrow` facts and the checks those facts determine:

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

The narrowing uses its own predicate, `narrow`, because a block's check
also sees the authority block's facts: a check over `grant` would be
met by the admin token's `grant("*", "*")` and narrow nothing. The
expiry check carries its instant inline for the same reason: a check
over an `expires` fact would be met by any block's expiry.

The daemon reads each block by printing its source and comparing it with
the form its facts determine. A label is validated before it reaches
datalog, as grant segments are today. With expiry off, blocks carry no
`issued_at`, no `expires` and no time check.

## 2. Start-up checks and warnings

While expiry is on, the daemon refuses to start, naming the keys, when:

- a duration is zero or negative;
- `admin_renew_before` is shorter than the hourly check of the host
  file;
- `admin_renew_before` or `refresh_window` is not shorter than
  `admin_lifetime`;
- `clock_skew` is not shorter than `scoped_max_lifetime`.

With expiry off, it says so in its banner and at WARN:

```text
edge: TOKEN EXPIRY IS OFF ([edge.tokens] expiry = false): tokens this daemon mints never expire. For tests and CI only.
```

It also logs one WARN line for each duration key set in the file, since
those keys are then ignored:

```text
edge: [edge.tokens] admin_lifetime is ignored while expiry is off
```

When it mints a new admin token for the host file, it logs a WARN that
gives the reason:

```text
edge: wrote a new admin token (id 5c0e9b21a7f4) to <state>/edge/admin.token: the token there had expired. Every client paired from the old one must pair again; clients on this host do it by themselves.
```

When it opens a control-plane store it has just created under an edge
identity it loaded, it logs a WARN, puts the same line in its banner,
and raises the `edge.revocations_lost` alert:

```text
edge: the control-plane store at <cache>/control-plane.db is new, but the edge identity at <state>/edge is not: every token revoked under this identity before now is accepted again. Restore the store from a backup, or rotate the identity.
```

## 3. Writing a token to disk

Each writer of a token follows the same steps, so an interrupted write
never loses the token that works:

1. Write a temporary file in the same directory, created 0600, never
   chmodded afterwards.
2. Flush it to disk.
3. Rename it over the old file.

A reader sees either the old token or the new one, never part of one.

- **The host file.** The daemon logs the path and the new expiry, never
  the token. A write that fails is logged and tried again at the next
  hourly check, and the daemon keeps serving.
- **`fq`.** `connections.toml` is written under its existing lock. A
  refreshed token replaces the stored one only if the store still holds
  the token this process presented, so a refresh never undoes a
  concurrent `fq connect`. A refresh that cannot be stored is a warning
  on stderr, and the command still runs, since the old token is still
  valid.
- **The dashboard.** It writes its token file the same way (§4). It
  refreshes once at a time, however many page requests find the token
  due together.

## 4. The dashboard's token file and its seed

The dashboard keeps its live token in a file it owns, `--edge-token-file`
or `FQ_EDGE_TOKEN_FILE`, in a directory it can write. On the dogfood
stack that directory is a small volume of its own, which backups leave
out: a seed or a new attenuation replaces what it holds.

`FQ_EDGE_TOKEN` is the file's seed. The file records, beside the token,
a SHA-256 digest of the seed it came from, never the seed itself. A
refresh keeps the digest, since the refreshed token still descends from
that seed. At start the dashboard chooses its token:

1. If the file holds a token, and the seed's digest matches the one
   recorded, it uses the file's token.
2. If the seed differs from the one recorded, for example a new token
   with wider grants, it presents the seed. Once the daemon accepts it,
   it writes the seed and its digest to the file. If the daemon refuses
   it, the dashboard keeps the file's token and says, on its pages and
   in its log, that the new seed was refused and why.
3. If the file holds no token, or the daemon refuses the file's token,
   it presents the seed and, once the daemon accepts it, writes it to
   the file.

A seed is read at start, because an `env_file` is read only when the
container is created, so a new seed takes effect on recreate.

Without a token file, the dashboard presents its seed and keeps a
refresh in memory only. It says at start that a restart after the
token's lifetime will need a new seed.

With no usable token, the dashboard stays up. Each page says it is not
paired, gives the daemon's reason, and shows the command that mints a
token for it. Its liveness probe still answers, so an unattended deploy
does not roll it back. While it is not paired, it reads the file again
on every request, so a token written there takes effect at once.

**Minting a seed.** Attenuate the host file's token, which the daemon
keeps in the current form. Do not attenuate a stored pairing, which may
still hold a token in the old form: a token in the old form carries no
times, and so does any attenuation of it, and the daemon refuses both
once tokens are enforced. On the dogfood stack:

```sh
docker compose exec fqd sh -c 'fq token attenuate --label dashboard \
  --token "$(cat /var/lib/factor-q/state/edge/admin.token)" \
  --grant read:agent --grant read:control --grant read:cost \
  --grant read:event --grant read:invocation \
  --grant read:operator_signal --grant read:turn'
```

## 5. Pairing from the daemon's files

`fq` finds the daemon's state directory from its environment, as the
daemon does: `FQ_STATE_DIR`, else `$XDG_STATE_HOME/factor-q`, else
`~/.local/state/factor-q`. It does not read `fqd.toml`.

The daemon writes a third public file beside `fingerprint`:
`edge/address`, the address a client on its host dials. That is the
edge's bound address, or the loopback address on the same port when the
daemon bound every interface. The daemon rewrites it at every start,
since the bind can change.

When `fq` has no pairing for the address it is about to use, or the
daemon refuses its stored token, and it can read `edge/admin.token` and
`edge/fingerprint`, it pairs itself:

1. It takes the address from `--addr`, else from `fq.toml`'s
   `[daemon] addr`, else from its single stored pairing, else from
   `edge/address`.
2. It refuses if a pin is already stored for that address and differs
   from `edge/fingerprint`. That address is then another daemon, and it
   says so instead of pairing.
3. It dials the address pinned to `edge/fingerprint` and presents the
   token in `edge/admin.token`.
4. Once the daemon accepts the token, it stores the pairing and says on
   stderr:

```text
fq: paired with 127.0.0.1:9470 from the daemon's own files in /var/lib/factor-q/state/edge
```

## 6. The register and the commands

A register row holds:

- the id;
- its parent's id;
- its kind: `admin` or `attenuated`;
- its label;
- its grants, or its narrowing;
- its issue time;
- the latest expiry the daemon knows for it;
- when the daemon first saw it.

A revocation row holds the id, when it was revoked, and the id of the
token that revoked it.

`fq token list` (and `--json`):

```text
ID            KIND        LABEL      GRANTS                         PARENT        EXPIRES            STATUS
3f9a1c2e70b1  admin       -          *:*                            -             2027-01-06 10:00Z  live (this client)
8b20d4aa915c  attenuated  dashboard  read:agent read:control +5     3f9a1c2e70b1  2026-12-08 09:12Z  live
c1e07f550d2e  attenuated  ci         read:event                     3f9a1c2e70b1  2026-12-05 14:00Z  expired
71d2b9e04a6f  attenuated  -          read:*                         3f9a1c2e70b1  2026-12-09 08:00Z  revoked 2026-12-07 11:02Z by 3f9a1c2e70b1
Attenuated tokens appear once the daemon has seen them presented.
```

`fq token revoke <id>` takes either of two forms:

- A full id, or a prefix of at least eight characters that names one id
  the daemon knows.
- A full id the daemon does not know, which is recorded as given. Only
  an admin token can record one.

`fq token revoke --token -` reads a token on stdin, which keeps it out
of the shell's history. It sends the token so the daemon can check its
signature and register its chain, and revokes that token's own id.

When the id is one that the caller's own token carries, `fq` asks for
confirmation at a terminal, and requires `--yes` from a script.

```text
revoked 8b20d4aa915c (attenuated, "dashboard": read:agent read:control read:cost read:event read:invocation read:operator_signal read:turn)
and every token attenuated from it: none that the daemon has seen
```

```text
revoked 3f9a1c2e70b1 (admin: *:*) and every token attenuated from it, 2 that the daemon has seen:
  8b20d4aa915c  attenuated  dashboard
  c1e07f550d2e  attenuated  ci
The admin token on the daemon's host was one of them: the daemon wrote a new one to <state>/edge/admin.token.
Clients on the daemon's host pair again by themselves; re-pair the others from it, this one included.
```

## 7. Restore, step by step

`fqd revocations export <file>` writes JSON holding:

- the edge identity the list belongs to, as its token root's public key;
- for each revocation, the id, when it was revoked, and the id of the
  token that revoked it.

`fqd revocations import <file>` checks that the file's identity is the
one in the state directory beside the store. It then inserts the ids the
store lacks, and reports how many it added.

`restore.sh` runs these steps in order:

1. Before anything else, it prints:

   ```text
   restore: <set> was taken 2026-12-01T03:30:00Z.
   restore: a restore loses every token revocation made after its backup was taken: a token revoked since 2026-12-01T03:30:00Z works again once this backup is back, unless the current revocations are carried across.
   ```

2. It takes the stack down. On the build the live store belongs to (the
   tag `.env` names before the restore), it runs
   `fqd revocations export`. Three outcomes are possible:
   - The export fails. The script brings the stack back up on the
     untouched volumes and stops, unless `--lose-revocations` was given:

     ```text
     restore: could not read the live store's revocations (<the error>). Nothing was restored, and the stack is back up as it was. Run again with --lose-revocations to restore without carrying them.
     ```

   - There is no live store, as on a fresh host or after losing one:

     ```text
     restore: there is no live control-plane store here, so no revocation can be carried: every revocation made after 2026-12-01T03:30:00Z is lost. Revoke those tokens again (fq token revoke), or rotate the edge identity if you cannot tell which they were.
     ```

   - The export succeeds:

     ```text
     restore: carrying 4 revocations across the restore
     ```

3. It restores the volumes.
4. On the build the stack will come up on, it runs
   `fqd revocations import`, so that neither step opens a store a newer
   build wrote. Three outcomes are possible:
   - The import succeeds:

     ```text
     restore: imported 4 revocations into the restored store (1 was not in the backup)
     ```

   - The restored identity is not the one the list belongs to. The
     backup is of another instance, whose tokens none of the live ones
     match, so the script carries nothing and says so.
   - The build predates the change. It cannot hold the list, and the
     script says so.

5. It brings the stack up.

**The first restore across the change.** A restore runs the
`restore.sh` of the build `.env` names, so the first one across the
change may run a script from before it. That script prints no warning
and carries nothing. This loses nothing a revocation protects:

- If the live daemon predates the change, there is no list to lose.
- If `.env` was set back to an older build to restore an older backup,
  that build gives the expiry check no time. It cannot use any token in
  the new form, revoked or not.
