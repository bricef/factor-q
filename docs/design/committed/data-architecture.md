# Data Architecture

## Status

**Built, with one named exception.** Every step of the
implementation order in [§10](#10-implementation-order) shipped, and
this document is an account of the running system rather than a
proposal for one. The exception is
[§7.3](#73-nats-consistency-reconciliation--not-built), the NATS
consistency reconciliation, which was never written; that section
says so at its head and §5.5's crash table no longer relies on it.
The multi-node (v2) shape in §7.4 and §11 is likewise design — there
is no role flag and no separate worker binary.

Builds on
[`data-architecture-requirements.md`](./data-architecture-requirements.md);
references that document for the requirements baseline rather than
re-deriving it. Where the requirements doc surveys the open
solution space, this doc *commits* — to a contract, to a role
model, to a set of stores, to a backup unit, and to a named
recovery semantics. The open questions in
[§12](#12-what-this-doc-leaves-open) remain open by decision, not
by neglect.

## 1. What this document is

A single, committed answer to the questions raised in the
requirements doc, in the order they cascade:

1. The committed constraint that drove every other decision
   ([§2](#2-the-committed-constraint-tool-idempotency)).
2. The role boundary: control-plane and worker
   ([§3](#3-the-role-boundary-control-plane-and-worker)).
3. The runtime's contract with tool authors and operators
   ([§4](#4-the-runtime-contract)).
4. Decisions on the cross-cutting questions from
   [requirements §4](./data-architecture-requirements.md#4-cross-cutting-questions)
   ([§5](#5-decisions-on-cross-cutting-questions)).
5. The mapping from data shape to physical store
   ([§6](#6-shape-to-store-mapping)).
6. The recovery semantics on host restart
   ([§7](#7-recovery-semantics)).
7. The operator's backup story
   ([§8](#8-backup-unit)).
8. Schema additions: tables, events, contracts
   ([§9](#9-schema-additions)).
9. Implementation order for the v1 slice
   ([§10](#10-implementation-order)).
10. The v1-to-v2 evolution path
    ([§11](#11-v1-to-v2-evolution-path)).
11. What the doc leaves open for follow-ups
    ([§12](#12-what-this-doc-leaves-open)).

The doc is opinionated. Where alternatives were considered and
dismissed, the dismissal is named.

## 2. The committed constraint: tool idempotency

> The factor-q runtime cannot assume any tool — built-in or
> third-party — is safe to re-dispatch on recovery.

This is the load-bearing constraint. Tools span built-ins, MCP
servers, and arbitrary external integrations; idempotency cannot
be guaranteed across that surface. The guarantee must come from
the runtime's behaviour, not from a tool-author contract.

What this dismisses:

| Dismissed | Why |
|---|---|
| At-least-once tool dispatch | Re-dispatch on recovery is correctness-breaking under the constraint. |
| Async-per-invocation durability mode as default | Loses WAL records on crash; recovery cannot even flag the ambiguous case. |
| Group-commit durability as default | Same shape, smaller window. Same problem. |
| Auto-retry on tool failure (runtime layer) | Auto-retry assumes safe re-dispatch. The runtime cannot make that assumption. |
| Pure event-stream-as-WAL with async ack | Same loss-of-records problem. |
| Any persistence design that requires tools to be idempotent | Dismissed by construction. |

What this forces:

| Forced | Consequence |
|---|---|
| At-most-once-or-flagged-as-ambiguous dispatch contract | Per the requirements doc §4.1. |
| Three-state WAL record per dispatch | `intent` / `dispatched` / `completed`. |
| Sync durability as the runtime default | No async modes in v1. |
| Operator-visible surface for ambiguous middle-state cases | A control-plane responsibility. |
| Same WAL contract for LLM calls | Same crash shape; same accounting. |

Idempotency keys remain useful as an *additive opt-in*: tools
that support them let the runtime turn ambiguous cases into
safe-retry. Not required, not load-bearing for v1.

## 3. The role boundary: control-plane and worker

factor-q's runtime separates into two roles. v1 collapses them
into a single `fqd` process for deployment simplicity; the
internal interface is real and the v2 split is a deployment
change rather than a redesign.

### 3.1 Roles defined

**Control-plane**: the global view. Responsible for:

- Trigger ingestion from NATS and routing to a worker.
- Projection over the audit log; operator queries hit here.
- Schedule / cron entries (pricing refresh, scheduled triggers).
- Coordination state: which workers exist, which invocations
  are claimed by which worker, which invocations are stuck or
  ambiguous globally.
- Pending waits: approval gates, time-based wakeups, webhook
  receivers. Control-plane fires them when the signal arrives.
- Completed-invocation archive (after migration from the
  worker that ran them).
- Operator-facing CLI/HTTP endpoints.

**Worker**: where work happens. Responsible for:

- Claiming invocations the control-plane routes to it.
- Running the reducer-runner host loop for claimed invocations.
- Owning local in-flight reducer state and the WAL for those
  invocations (intent / dispatched / completed records).
- Owning the per-invocation workspace dir on local disk.
- Executing tool calls (in-process built-ins, MCP, shell).
- Issuing LLM calls and recording them through the WAL.
- Reading pricing / agent / config from a control-plane-
  published source (or a local cache thereof).
- Publishing lifecycle events to NATS as it goes.

### 3.2 Why this separation

Five reasons it pays its weight:

1. **Operator mental model.** "Where do I query things?" →
   control-plane. "Where does work happen?" → worker. The audit
   log is still where events are published; the projection of it
   lives in one well-named place.

2. **Scaling characteristics differ.** Control-plane is
   read-heavy, coordination-heavy, low-throughput. Workers are
   I/O-heavy, write-heavy, scaling with concurrent invocations.
   Different sizing, different replication needs.

3. **Failure modes decouple.** A worker crash loses its in-flight
   invocations — recoverable per the WAL contract. Operator
   queries and trigger routing keep working via the
   control-plane. A control-plane crash means no new triggers
   dispatch, but in-flight invocations on workers continue.
   Either failure has bounded consequences.

4. **Backup splits cleanly.** Control-plane backup = projection
   DB + coordination state + schedule. Worker backup = in-flight
   state + workspaces. Each artefact serves a clear recovery
   scenario.

5. **Composes with v1.** In v1 the two roles share a process,
   but the boundary is real. v2 lifts the worker out as a
   separate `fqd --role=worker` deployment without
   redesigning contracts.

### 3.3 Invocation locality (not project pinning)

An invocation is **claimed by exactly one worker for its
lifetime** and runs on that worker until it terminates. This is
*invocation-pinning*, not project-pinning. The reason is
workspace locality during execution: tool calls within an
invocation read and write the same workspace dir, and that dir
lives on the worker that's running the invocation.

What this is **not**:

- Not a per-project deployment boundary. Any worker can run any
  agent's invocations; the operator does not have to set up
  separate workers per project.
- Not a long-term affinity. Once an invocation completes, the
  worker forgets it. The next invocation of the same agent goes
  wherever the scheduler routes it.
- Not a hard constraint on agent placement. The scheduler can
  use agent declarations as preferences (e.g., "this agent
  prefers high-CPU nodes") but pinning is invocation-scoped.

What this **does** mean:

- The control-plane assigns each new invocation to a worker at
  trigger time. Once assigned, the assignment is immutable for
  that invocation's lifetime.
- A worker crash drops all in-flight invocations on that
  worker. Each is surfaced via the WAL contract: safe-cases
  resume on recovery; ambiguous cases require operator decision.
  Invocations cannot be migrated to a different worker mid-flight.
- Workspace storage is **local to the worker** that ran the
  invocation. Workspaces don't move. A worker that's
  permanently lost takes its workspaces with it; the operator
  decides what to do with the audit-trail-only record.

### 3.4 v2-only: the deployment shape

In v2, an operator runs:

- One control-plane process (HA pair optional).
- N worker processes, sized to the load.
- Shared NATS cluster.

Each worker registers with the control-plane on startup
(via NATS subject) and starts heartbeating. The control-plane
maintains the live worker membership view. Trigger routing
picks among healthy workers; ownership of an invocation is
recorded in coordination state.

In v1, a single `fqd` process plays both roles; the worker
membership view contains exactly one entry; trigger routing is
trivial. The contracts are exercised — they just don't do
much.

## 4. The runtime contract

What an operator can assume after a crash. Stated in the
declarative form an `fq` man page would use.

### 4.1 Tool dispatch

For every tool dispatch the runtime initiates, exactly one of the
following holds after recovery:

- **`intent` only** — the tool was *not* started. Safe to
  re-issue. Recovery proceeds automatically on the same worker.
- **`completed` recorded** — the tool ran and its result is
  durably stored. Recovery proceeds with that result. The tool
  is not re-issued.
- **`dispatched` without `completed`** — *ambiguous*. The tool
  may have run partially, fully, or not at all. The control-plane
  surfaces this case to the operator. **No auto-recovery.**

### 4.2 LLM calls

Same shape. LLM calls touch external systems and cost money;
crashing mid-call leaves the same ambiguity. The same
three-state record applies.

A call that fails is closed `completed` with `is_error` and its
cost, and only then are its `llm.dispatched` and `llm.failure`
published. The `llm.failure` is the only event that carries the
call's usage and cost, so the row keeps it, envelope and
`event_id` included, written by the statement that closes the row
(`llm_dispatch.failure_event`, worker schema v13,
[#1108](https://github.com/bricef/factor-q/issues/1108)). A crash
after the close and before the run's terminal mark leaves the run
in flight with that row; the next start reproduces the failure
from it, publishing the kept `llm.failure` first and then the
run's `failed`, whose totals are rebuilt from the run's rows. A
copy of `llm.failure` that had already reached the stream is the
same event: the stream's `Nats-Msg-Id` dedup drops the second
inside its 120 s window, and the projection's upsert on
`event_id` keeps one row past it, so the cost is counted once.

A call that succeeds is closed `completed` with its response and
cost, and only then is its `llm.response` published, the only
event that carries a successful call's usage and cost. The
statement that closes the row keeps that event too, envelope and
`event_id` included (`llm_dispatch.response_event`, worker schema
v14, [#1168](https://github.com/bricef/factor-q/issues/1168)), and
the row lets it go once the publish returns. A run waits for each
publish before it does anything else, so only its last call can
still keep one: its drive ended at that publish, on a bus error or
a stop, or just after it. The resume publishes the kept event
before the run goes on, and the run's next events chain on from
it; a copy that had already reached the stream is the same event,
counted once as above. A drain or a halt stops a run at a step
boundary, after the row let its copy go, so a resume after one
publishes nothing again.

A sampling or elicitation call, made while the tool that asked for
it runs, fails without ending the run. Its row keeps its
`llm.failure` as an agent turn's does, but lets it go once the
publish returns, as a successful call's row does, since the run goes
on ([#1167](https://github.com/bricef/factor-q/issues/1167)). A stop
at such a call's publish leaves the tool's row `dispatched`, so the
run is ambiguous; once an operator's `fq invocation resume` has
recorded the tool's interrupted result, the resume publishes what the
call's row still keeps, its `llm.failure` or `llm.response`, before
the run goes on, counted once as above.

An `llm.response` the broker refuses for its size goes out without
its parts in its place, with the same `event_id`, carrying the
call's usage and cost, and the run then ends on the refusal's
`payload_too_large` `failed`
([#1017](https://github.com/bricef/factor-q/issues/1017)). Before it
goes out, the row keeps it in the whole event's place, and keeps it
after; the answer stays in the row's `response`. A stop before the
run's end leaves it for the resume, which publishes the same event
again and ends the run on the refusal it records, whatever limit the
broker has come back with; the copies count once as above. A resume
that measured the whole event instead would, under a raised limit,
publish it and go on with an answer the stream says it does not
hold, and so would one that found nothing owed because the row had
let its copy go.

### 4.3 Reducer state

Between any two `step` calls, the reducer's state blob is
durable on the worker that owns the invocation. On worker
recovery (process restart, same host), the host loop resumes
from the last durable state with the appropriate `last_result`
value drawn from the WAL.

If the previous dispatch was ambiguous, the runtime stops and
surfaces the case rather than guessing a `last_result`.

If the worker is permanently lost (host failure, disk loss),
the in-flight invocation is unrecoverable. Its audit trail in
NATS is intact; the operator decides whether to mark it failed
or attempt manual reconstruction.

### 4.4 Operator surface for ambiguous cases

Ambiguous cases are surfaced by the **control-plane**, which
aggregates them across workers. The v1 surface is a set of
non-interactive subcommands rooted at `fq invocation` (per-
invocation triage) and `fq workers` (worker liveness), with
`fq status` summarising what needs attention:

```console
$ fq status
...
Recovery state
  Ambiguous invocations: 2
    -> `fq invocation list --status=ambiguous` to inspect
    -> `fq invocation drop <id>` to triage individually
  Stale workers: 1
    -> `fq workers list --stale-only` to inspect

$ fq invocation list --status=ambiguous
invocation  status     agent                    worker     arch
inv_abc12   ambiguous  code-reviewer            w-001      no
inv_def34   ambiguous  doc-bot                  w-001      no

$ fq invocation drop inv_abc12 --reason "stuck on flaky network"
```

`fq invocation drop` publishes
`invocation.operator_recovered` (see event-schema.md), after any
event the run's worker rows keep for a resume, when the dropping
daemon holds those rows in flight and is not driving the run, and
with the run's totals as those rows record them
([#1169](https://github.com/bricef/factor-q/issues/1169)). A live
drop, or one published by a daemon that holds none of the run's
rows, publishes nothing first: the archive sweeper of the daemon
that holds them publishes what they still keep once the drop's fold
has finished the row, before the run's archive
([#1199](https://github.com/bricef/factor-q/issues/1199); see the
crash semantics in §5.5). The
coordination consumer's handler records the termination request
beside the run's outcome
([#1070](https://github.com/bricef/factor-q/issues/1070)): a run that had not ended
ends `Failed`, by the drop, until its archive lands, and one that
had ended keeps its ending. It writes no `invocation_archive`
row; the worker's archive brings the run's state. A late
`invocation.archived` saying `completed` from a still-alive
worker is the run's own ending, and replaces the drop's while
its archive has not landed.

`fq invocation resume <id> [--reason <text>]` recovers an ambiguous
invocation through the daemon that owns its worker store. It completes each
stuck `dispatched` tool row with a durable synthetic interrupted result, then
re-drives the existing `SafeReplay` path. The notice explicitly says execution
is unknown so the model can inspect external state before deciding whether to
retry. `fq invocation drop` remains the alternative when progress should be
abandoned. The contract — *that
ambiguity is operator-visible across the cluster and not
silently resolved* — is preserved by drop. Node-level
recovery, for a worker or a control plane that does not come
back, has no verb and is not built: the step-9 plan
(`docs/plans/closed/2026-05-22-operator-cli.md`) reserved a
`recover` verb for it and did not build one (§9.4), and
nothing consumes `worker.orphaned`
([#475](https://github.com/bricef/factor-q/issues/475)).

Until full step-resume lands, the sanctioned interim is
**operator resume via interrupted-result injection**
(decision 2026-07-23, prompted by the `019f7ea9` post-crash
triage — an ambiguous run whose finished-but-uncommitted work
had to be salvaged by hand): an operator verb completes the
stuck `dispatched` row with a synthetic result that says,
unmistakably, *"this call was interrupted by a crash; its
effects are unknown — verify the world before building on
it."* That flips the WAL into the safe-replay shape and hands
reconciliation to the model — the one component that can
*look* (inspect the workspace, query the world) rather than
guess. The never-guess invariant holds because the runtime
fabricates no outcome: it labels its ignorance honestly, and
the injection is an operator-initiated event on the audit log
(same audit posture as `drop`). The injected result should
ride the host-to-agent notice format (#88) so interruption
reads uniformly to the agent whether it came from drain, tool
refresh, or a crash. Idempotency-keyed tools (§2) remain the
additive path that turns these cases into safe-retry with no
injection needed.

### 4.5 What the contract does NOT promise

- No promise that any particular tool is safe to re-run. Tools
  declare their own semantics; the runtime treats them all as
  potentially side-effecting.
- No promise of zero ambiguous cases. The two-failure-modes-
  one-WAL-state proof in requirements §4.1 stands.
- No promise that an invocation can migrate between workers
  mid-flight. Workspace locality forbids it in v1/v2.
- No promise that the reducer's state survives a version
  upgrade across incompatible schema changes (see §5.6).
- No promise of secret-handling beyond what the OS filesystem
  provides (see §5.4).

## 5. Decisions on cross-cutting questions

In the order they cascade.

### 5.1 Tool idempotency contract — DECIDED

**At-most-once-or-flagged-as-ambiguous.** Three-state record
(`intent` / `dispatched` / `completed`) per dispatch, applied to
both tool calls and LLM calls.

The "dispatched" state is recorded *after the tool returns
control to the runtime, before the result is durably written*.
This is the genuine source of recovery ambiguity. The window is
small but cannot be eliminated.

### 5.2 Default durability mode — DECIDED

**Sync.** Each WAL transition is durable before the runtime
proceeds.

Named loss bound: in sync mode, on crash, you lose at most one
in-flight dispatch (the `dispatched`-without-`completed` row)
per affected worker. Recovery surfaces it as ambiguous; no
record is silently lost.

Async modes are deferred. They are not ruled out — a per-agent
opt-in is a defensible v3 addition. v1 ships sync-only.

Latency cost (named, not hand-waved): a sync write to local
SQLite is single-digit milliseconds on commodity SSDs. An
invocation with 5 LLM calls and 5 tool dispatches incurs
roughly 20 sync writes (intent + dispatched + completed × 2
per pair). ~100ms of added latency per invocation, sitting
next to LLM calls that take seconds. Acceptable.

### 5.3 State retention — DECIDED

**Delete on acknowledged hand-off, then age the archive out on a
30-day window. Operator configurable.**

Concrete:

- Invocation reaches `Completed` or `Failed` on a worker → state
  row marked `terminal_at = now()`.
- Worker emits `invocation.archived` to NATS. The control-plane
  consumer copies the final state into `invocation_archive` and
  replies `invocation.archive_acked` on the worker-scoped subject.
  **The ack is what deletes the worker's local state row** — not a
  timer. Until it arrives the row is held, and the worker's retry
  sweeper republishes `invocation.archived` every 10s indefinitely;
  after 60s past `terminal_at` it also logs a warning once per row,
  which is an operator signal, not a deadline. Correctness over
  cleanup: an unacknowledged row is never dropped.
- Background sweep on the control-plane deletes archive rows where
  `archived_at < now() - retention_days` — keyed on when the
  control-plane wrote the row, not on when the worker finished, so
  the window measures how long the record has existed to be read.
  The same sweep prunes the rebuildable projection `events` table on
  the same cutoff, **except rows carrying `total_cost`**, which are
  kept indefinitely because spend figures must outlive retention.
- Operator override: `fqd.toml` key `state.retention_days`
  (default 30). `-1` disables the sweep.
- Operator-driven force: `fq invocation drop <id>`.

Why 30 days: it matches the event stream's own `MaxAge`, which is
the number that actually constrains it. Set the archive window
longer than the stream's and the archive becomes the sole holder of
records that can no longer be re-derived — the inversion this sweep
exists to prevent. Below that ceiling the choice is a debugging
convenience with no correctness implication.

**Not to be confused with `state.stale_worker_retention_days`**,
which defaults to 7 and bounds a different table: how long a
`coordination_worker` row that has already gone *stale* is kept
before collection, **or with `state.trigger_claim_retention_days`**,
which defaults to 90 and bounds the dispatcher's `trigger_claim`
table, counted from each claim and never shorter than the trigger
stream's message age plus a day
([ADR-0032](../../adrs/accepted/0032-exactly-once-trigger-dispatch.md)).
The three windows are independent, disable independently on their own
`-1`, and hold unrelated things — the record of work that finished,
the roster of daemons that died, and the record of which trigger
delivery started which run.

### 5.4 Secret handling — DEFERRED, NAMED

State rows can contain conversation history with arbitrary text.
A tool that returns a credential, a user who pastes one in, an
LLM that echoes one back: all end up in the state blob.

**v1 stance:** state files are at-rest in plain SQLite.
Encryption is the operator's concern, handled by disk-level
encryption (LUKS, FileVault, BitLocker) on the host. factor-q
does not implement application-level encryption.

This is a deliberate non-decision rather than an oversight.
v1 addresses retention (§5.3) and operator-driven deletion.
Encryption-at-rest, right-to-delete tooling, and access control
are deferred to a future ADR: `secret-handling-in-persisted-state`.

For v1 operators: don't store factor-q state on shared
filesystems; use disk encryption if the host warrants it.

### 5.5 Cross-store consistency — DECIDED

**Each worker's SQLite is the source of truth for its in-flight
invocations. The control-plane's SQLite is the source of truth
for coordination, schedules, and the completed archive. NATS
holds the audit log — for 30 days, and then not at all.**

That last clause is deliberate. ADR-0011 made NATS the source of truth
for events; [ADR-0026](../../adrs/accepted/0026-event-log-system-of-record.md)
overturned exactly that in 2026-07 and named a CAS-backed archive
service in its place, which has not been built. So the audit log has no
system of record: it has a retention window, past which the payloads
are gone and only cost-bearing projection rows survive. The two SQLite
rows above are unaffected — they were never derived from NATS — but
nothing in this table should be read as promising the trail is kept.

Today's invariant — "SQLite (projection) is rebuildable from
NATS" — held because SQLite carried only projections. After this
proposal, SQLite (in two forms) carries new source-of-truth
data. The invariant changes:

> | Store | Tables | Source of truth? | Rebuildable from NATS? |
> |---|---|---|---|
> | Projection SQLite (`projection.db`) | `events`, `invocation_summary`, `triggers` | No | **Yes** |
> | Control-plane SQLite (`control-plane.db`) | `coordination_*`, `schedule_entry`, `pending_wait`, `invocation_archive` | **Yes** | No |
> | Per-worker SQLite (`worker.db`) | `invocation_state`, `tool_dispatch`, `llm_dispatch` | **Yes** | No |
>
> The rebuildable row is its own file, not a table prefix inside the
> control-plane's. That is the point of the split (§11): the one store
> you can delete and replay is physically separable from the two you
> cannot, so a restore procedure can act on that distinction. Cost-bearing
> `events` rows are the exception that proves it — kept past the sweep
> because past NATS retention nothing can re-derive them.

Write order at every dispatch boundary on a worker:

1. **Persist `intent` to worker SQLite** (sync). Durable commit
   point. Nothing has happened externally yet.
2. **Publish `tool.call` to NATS** (sync ack). The audit event.
3. **Execute the tool.**
4. **Persist `dispatched` to worker SQLite** (sync).
5. **Persist `completed` to worker SQLite** (sync) with the
   result.
6. **Publish `tool.result` to NATS** (sync ack).

Crash semantics:

- (1)→(2): SQLite ahead of NATS by one intent row. Execution is
  correct — the WAL has what recovery needs — but the audit event
  is lost. §7.3's republish was to close this and is **not built**.
- (2)→(3): safe. Intent recorded, nothing happened externally.
  Re-dispatch is correct.
- (3)→(4): ambiguous. Intent recorded, dispatched not, but tool
  may have started. **Operator surface.**
- (4)→(5): ambiguous. Dispatched recorded, completed not.
  **Operator surface.**
- (5)→(6): safe for execution — the result is durable and replay
  continues from it — but the `tool.result` event is lost, on the
  same unbuilt republish. Same shape as (1)→(2).

The two lossy windows cost audit completeness, not correctness. A
reader of the raw NATS stream cannot assume it holds every event a
worker committed; a reader of the projection sees the same gap, since
the projection is folded from that stream.

Each worker's WAL is consulted independently on its own restart;
the control-plane's view of "what's stuck globally" comes from
each worker reporting its ambiguous cases via NATS on recovery.

**Archive hand-off** (terminal invocation → control-plane,
covered in §9.3) uses the same SQLite-first write order. On
reaching terminal:

1. **Persist `terminal_at` to worker SQLite** (sync). Already
   stamped by the reducer runner's per-step terminal upsert, or,
   for a mid-step failure, by the write `end_mid_step` makes
   before it publishes ([#1070](https://github.com/bricef/factor-q/issues/1070)). The terminal write — a
   `completed`, a `failed` the reducer itself decides, or a
   mid-step `failed` — also stores that event itself, envelope
   and `event_id` included, in `terminal_outcome` (worker schema
   v12,
   [#823](https://github.com/bricef/factor-q/issues/823),
   [#946](https://github.com/bricef/factor-q/issues/946)). It is
   the only event that carries the outcome (task status, result
   summary, cost and totals; or the failure's kind, message, phase
   and partial totals), so it is made exactly as durable as
   `terminal_at`.
2. **Publish `completed` or `failed` to NATS** (sync ack). The
   lifecycle event the rest of the system reads. Once a stored
   event is acked, the row's `terminal_published_at` is stamped
   (sync).
3. **Publish `invocation.archived` to NATS** (sync ack). Carries
   the final state blob for the control-plane to archive.
4. **Mark the worker SQLite row `archive_status = 'pending'`**
   (sync). Stamps `archive_published_at` so the retry sweeper
   can measure age.

Crash semantics:

- After (1), before (2)/(3): recovery on restart sees a terminal
  row with `archive_status IS NULL` and the retry sweeper picks
  it up via `list_archive_pending`'s NULL-first ordering. While
  the row's `terminal_outcome` is unstamped it republishes that
  stored event first and stamps it, then publishes
  `invocation.archived`. The republish is the lost event itself,
  `event_id` and original timestamp included. Delivery is
  at-least-once: if the original did land (a lost ack, or the
  run loop racing the sweep), JetStream's `Nats-Msg-Id` dedup
  drops the copy only inside the event stream's 120 s
  `duplicate_window`. A heal later than that puts a second
  message with the same `event_id` on the stream, and consumers
  idempotent on `event_id` (the projection's upsert) still see
  one event.
- A row an operator's drop finished stores no ending of the
  run's own. Before its first `invocation.archived`, and before
  anything else of the row's, the sweeper asks the worker's
  runner to publish what the run's WAL rows keep for the stream:
  a call's `llm.response` or `llm.failure` whose publish failed
  after a live drop, or before a drop another daemon handled
  ([#1199](https://github.com/bricef/factor-q/issues/1199)).
  They are the very events, `event_id` included, and count once
  as above. While the runner still drives the run, the sweeper
  leaves the row for a later pass: the step under way may yet
  keep an event, and the archive's ack would delete the row. A
  publish that fails ends the pass before the archive.
- The stored event is read back through `Event::from_wire`, as
  every consumer reads the log. A stored event that this build
  cannot read, or that could not be this row's terminal event,
  **holds** its row. Unreadable means malformed, or (the
  realistic case) an envelope `schema_version` from an older
  build that went unpublished across an event-schema bump;
  republished, it would halt every durable consumer on the
  stream. Not this row's means another invocation's event, or
  one that is neither `completed` nor `failed`. The sweeper
  publishes neither the stored event nor `invocation.archived` for
  a held row, logs it at error level once per daemon run, and
  carries on with the other rows. It publishes
  `invocation.ending_held` in their place, once per daemon run,
  which the control plane folds as the ending the row's phase names
  ([#1071](https://github.com/bricef/factor-q/issues/1071)). Archiving without it would
  discard the only copy of the outcome. No later build reads an
  older event version, so the hold lasts **until an operator
  releases the row**. The procedure is in
  [When the archive sweeper holds a terminal row](../../guide/operating-the-daemon.md#when-the-archive-sweeper-holds-a-terminal-row);
  it archives the invocation without its outcome. Until then,
  the control plane sees that invocation as not archived.
- An event the broker refuses for its size (`max_payload`),
  whether the stored terminal event or `invocation.archived`,
  which carries the whole state blob, **holds** its row the same
  way: the row stays whole, the pass goes on to the rows behind
  it, and the hold is logged once per daemon run. A hold of the
  stored terminal event publishes `invocation.ending_held` in its
  place, as above. A size refusal
  is the only publish error treated per row; any other ends the
  pass, since a broker that is down refuses every row alike. The
  held row is not serialised again in that run, because the bus
  reads the limit only at connect; the next start offers it
  again. A row whose `agent_id` or `invocation_id` cannot go on
  an event (the runtime never writes one) is held too, until an
  operator corrects it. `fq doctor` and `fq status` list every
  held row, whatever the cause, with the reason and the remedy
  ([#981](https://github.com/bricef/factor-q/issues/981)).
- The mid-step failure sites mark the row terminal with the
  `failed` stored, *then* publish it, like the loop's terminal
  write: a lost `failed` there is the sweeper's to republish, and
  the row is not left in flight. The mark lands only on a row
  still in flight, as an operator's drop marks it, so one of the
  two wins.
- Between (3) and (4): the event went out but the row is still
  NULL. The next sweeper tick treats it the same way and
  republishes; the control-plane's `insert_archive` is
  idempotent on `invocation_id` so the second publish is a no-op
  on the archive table, and the ack still flows.
- After (4): the row is `'pending'`; the sweeper republishes on
  its cadence until `invocation.archive_acked` arrives on the
  worker-scoped subject and the local row is deleted.

The retry sweeper's "correctness over cleanup" rule (never
delete a row that has not been acked, held or not — see
`archive_retry.rs`) means a control-plane outage keeps the row
indefinitely on the worker
rather than risking silent data loss.

### 5.6 Schema evolution — DECIDED, MINIMAL

**Refuse-and-flag across incompatible schema changes.** Each
state blob carries `schema_version: u32`. On resume, mismatched
versions fail loudly. Operator decides whether to drop and
restart the invocation or roll the runtime back.

Why this answer:

- Single-operator, self-hosted, no timeline pressure.
- Building a migration framework before the schema has settled
  is over-engineering.
- "In-flight invocations don't survive incompatible upgrades"
  is an acceptable contract for this stage of the project,
  *if it's named*. Silently failing on resume is not.

In a control-plane / worker split, schema versions advance
independently per role: a control-plane can be upgraded ahead of
its workers (or vice versa) only across compatible versions.
Incompatibility surfaces at startup with a clear message
identifying which role and which schema is mismatched.

Concrete behaviour, and it is coarser than the paragraph above
implies. The check happens once, when a store is opened, on the whole
database rather than per invocation — each store records a version in
`schema_meta` and compares it against the binary's constant
(`WORKER_SCHEMA_VERSION`, `CONTROL_PLANE_SCHEMA_VERSION`). Only one
direction refuses:

- **Database older than the binary** → migrations run forward
  automatically. No operator involvement, no flag.
- **Database newer than the binary** → the open fails with
  `IncompatibleSchema`, naming both versions, and the daemon does not
  start. This is the downgrade case, and it is the only one the
  "refuse-and-flag" stance actually covers.

The check and whatever it decides happen in one transaction. The open
takes the store's write lock (`BEGIN IMMEDIATE`, on a connection of its
own) before it reads the version, and commits only once the migrations
and the new version are both written — or rolls back, which is also
how a refusal leaves a newer file untouched
(<https://github.com/bricef/factor-q/issues/970>). So a migration is
all-or-nothing: an upgrade interrupted anywhere, by an error or a
killed process, leaves the store at its old version with nothing
applied, and the next start runs it again from the beginning. And it
is serialised across processes, because the lock is SQLite's own: a
second process opening the same store waits — up to 30 seconds,
`SCHEMA_LOCK_WAIT` — for the first to commit, then finds the store
current. One step comes before that lock and cannot sit inside it:
switching a newly created file into WAL mode, which happens when the
store's pool first connects and which SQLite will not wait on. The
pool's connect is retried on `database is locked`, with a short
backoff, within the same 30 seconds, so two processes that create the
same store in the same instant end the same way as any other pair: one
creates and migrates it, the other waits and finds it current. Before
this, each migration statement committed on its own, so two openers of
a fresh file raced on the first `ALTER TABLE ADD COLUMN`, and a crash
between a migration and its version write left a store that failed
every later open.

So an operator never sees a per-invocation list of what is
incompatible, because the refusal is not per-invocation. The remedy is
to roll the binary forward again, or to delete the store and lose the
in-flight state deliberately.

> The error string the runtime printed used to point at
> `fq invocation drop --schema-mismatch`, a flag that never existed.
> That code defect was fixed on 2026-08-27: both schema-mismatch
> errors now state the remedy above and name which store to delete.

### 5.7 Multi-process / multi-node ownership — DECIDED

**Invocation ownership is recorded explicitly in the
control-plane. One worker owns an invocation for its lifetime;
ownership is immutable; ownership transfer on worker failure is
not supported in v1/v2.**

This is the load-bearing decision the requirements doc deferred.
The shape:

- Worker registration: each `fqd --role=worker` registers
  with the control-plane on startup (NATS subject; heartbeat).
- Invocation claim: when a trigger fires, the control-plane
  picks a healthy worker, records the assignment in
  `coordination_invocation_owner` (control-plane SQLite), and
  delivers the invocation to the worker via NATS.
- Lifetime: the worker owns the invocation until terminal. The
  control-plane does not reassign.
- Worker failure: in-flight invocations on a failed worker stay
  marked as owned. On worker restart, the worker reclaims its
  in-flight rows from its local SQLite and resumes per the WAL
  contract. If the worker host is permanently lost, the
  operator manually marks affected invocations failed.

A future v3 with multi-host workspace storage and
ownership-transfer-on-failure is possible but not designed
here. The v2 contract — invocations don't migrate — is
operator-comprehensible and matches the workspace-locality
constraint.

> **Trigger claims under this shape (added 2026-11-11).** What makes a
> trigger start one invocation is a durable claim row in the
> control-plane store, written by the dispatcher
> ([ADR-0032](../../adrs/accepted/0032-exactly-once-trigger-dispatch.md)).
> It was accepted as correct for one daemon. Under the v2 shape above it
> stays sound for as long as one control-plane process is the only
> consumer of the trigger stream, and three of its assumptions do not
> carry over by themselves: the claim is adopted from any other claimant
> id without evidence that the holder is gone; the "durably started"
> report that ends a claim is an in-process signal today and would
> cross to the control plane from another process; and nothing recovers
> the started invocations of a worker that does not come back
> ([#475](https://github.com/bricef/factor-q/issues/475)). The ADR's
> section
> [What this means for more than one worker](../../adrs/accepted/0032-exactly-once-trigger-dispatch.md#what-this-means-for-more-than-one-worker)
> takes each in turn and says what has to be decided before the role
> split. Read it before starting [§11](#11-v1-to-v2-evolution-path).

### 5.8 What was considered and dismissed

| Alternative | Why dismissed |
|---|---|
| Project-pinned workers | Rate limits accrue to API keys, not nodes; cost accounting is invocation-tree-based; failure blast radius is identical with or without pinning. The only argument that survived (workspace locality) is invocation-scoped, not project-scoped. |
| Symmetric / peer-to-peer worker model (no control-plane) | Operator surface gets fuzzy: where do queries live? Where does coordination state live? Splitting the role is cheap and clarifies. |
| NATS JetStream KV for state | Memory: NATS is for events, not general persistence. Adding KV blurs the role. |
| A separate KV store (sled, redb, fjall) | Adds an infra item without solving a problem SQLite can't. Hurts `just up` simplicity. |
| Postgres | Violates local-dev simplicity. No requirement justifies it at this scale. With per-worker SQLite, write throughput on any single file is bounded by that worker's invocations, well within SQLite's WAL-mode capacity. |
| Filesystem JSON files for state | Workable for v1 but doesn't compose with SQL queries ("what's stuck?", "what's ambiguous?"). No transactions across multiple files. |
| Direct worker→control-plane RPC for completed-invocation handoff | Adds a network protocol where NATS already does the job. Latency of NATS dwarfed by invocation duration anyway. |

## 6. Shape-to-store mapping

For each shape from
[requirements §1](./data-architecture-requirements.md#1-data-shapes),
the role and store.

| Shape | Role | Store | Reason |
|---|---|---|---|
| Append-only audit log | shared | NATS JetStream | Already load-bearing per ADR-0011. Bounded at 30 days; nothing holds it past that (see §5.5). |
| Work queue (triggers) | shared | NATS JetStream | Same transport, 24-hour window. The trigger's durable *record* is a projection row and is kept indefinitely. |
| Queryable projection | control-plane | Projection SQLite (`projection.db`) | Operator-queryable. Rebuildable from NATS, within the window. |
| Coordination: worker membership, invocation ownership | control-plane | Control-plane SQLite | Single source of truth for "what's running where." |
| Schedules / wakeups | control-plane | Control-plane SQLite | Time-driven; control-plane fires them. |
| Pending approvals / waits | control-plane | Control-plane SQLite | Control-plane wakes them on signal arrival. |
| Completed-invocation archive | control-plane | Control-plane SQLite | Migrated from worker on terminal status. |
| **Latest state per in-flight invocation** | worker | Per-worker SQLite | Local, fast, single-writer. Belongs with the WAL it underpins. |
| **Tool dispatch WAL** | worker | Per-worker SQLite | Three-state record per dispatch. Co-located with state for transactional consistency. |
| **LLM dispatch WAL** | worker | Per-worker SQLite | Same shape as tool WAL. |
| **Per-invocation workspaces** | worker | Worker filesystem | Critical state. Local to the worker that runs the invocation. Lifecycle bound to invocation. |
| Static configuration | operator | Filesystem (`fqd.toml`) | Operator-managed. Unchanged. |
| Agent definitions | operator | Filesystem (`agents/`) | Operator-managed. Unchanged. |
| Pricing cache | both roles | Filesystem (`<cache_dir>/pricing.json`; `<cache_dir>/openrouter-pricing.json` when a provider is routed through OpenRouter) | Rebuildable from network. Both roles may cache. |
| Cost/budget windows | derived | (control-plane projection) | Rebuildable from audit log via the projection. |

**Three source-of-truth physical stores per worker (local
SQLite + workspace dir + their handles into NATS). Two on the
control-plane (control-plane SQLite + its handles into NATS).**

## 7. Recovery semantics

Recovery is per-role.

### 7.1 Worker startup sequence

1. Open the worker's local SQLite. Acquire exclusive lock. On
   lock failure: refuse to start with a clear message about
   another worker process holding the file.
2. Verify schema version. On mismatch: refuse-and-flag per §5.6.
3. Connect to NATS. On unreachable: retry with backoff.
4. Register with the control-plane (NATS subject, heartbeat).
5. Query local `invocation_state` for rows with non-terminal
   `phase`.
6. For each non-terminal invocation, query local `tool_dispatch`
   and `llm_dispatch` for rows where the latest entry is
   `intent` or `dispatched` without a matching `completed`.
7. **Categorise:**
   - **Safe-resume**: latest dispatch row is `intent` only.
     Re-dispatch automatically.
   - **Safe-replay**: latest dispatch row is `completed`.
     Continue with the persisted result as `last_result`.
   - **Ambiguous**: latest dispatch row is `dispatched` without
     `completed`. Mark locally as held; publish
     `invocation.ambiguous` to NATS; do not auto-recover.
8. Report every invocation the WAL holds, non-terminal ones
   (ambiguous included) and terminal ones not yet archived, to the
   control plane as durably started. Its WAL row proves the durable
   start, and the trigger claim that has named the invocation since
   claim time is marked `durably_started` if it is still `claimed`, so
   a redelivery or a replay of its trigger is dropped rather than run
   a second time ([#959](https://github.com/bricef/factor-q/issues/959)
   for a run in flight,
   [#967](https://github.com/bricef/factor-q/issues/967) for one that
   finished). The control plane marks, in the same pass, every
   `claimed` row whose invocation it holds an ownership row for, which
   is where an archived run is on record once its WAL row is deleted.
   The worker reports and the control plane records; the control
   plane does not read the worker's store. In v1 the report is a
   direct write to the control-plane store, and the dispatcher cannot
   arbitrate claims until it has landed (§11.3).
9. Resume safe-resume and safe-replay categories automatically.
   Held ambiguous invocations don't block new triggers.

### 7.2 Control-plane startup sequence

1. Open the control-plane SQLite. Acquire exclusive lock.
2. Verify schema version.
3. Connect to NATS.
4. Subscribe to:
   - The audit stream for projection updates.
   - Worker heartbeats and `invocation.ambiguous` events.
   - Trigger queue.
5. Reconcile coordination state with live worker membership:
   - Workers seen heartbeating: marked alive.
   - Workers in `coordination_invocation_owner` but not
     heartbeating after a grace period: marked stale.
   - Invocations owned by stale workers: surface to operator
     via `fq workers list --stale-only`.
6. Begin trigger dispatch.

### 7.3 NATS consistency reconciliation — NOT BUILT

> **This section describes a mechanism that does not exist.** It is
> the one part of this document that is design rather than account,
> and it is called out here rather than moved because everything
> around it is built. `worker/recovery.rs` classifies; it does not
> reconcile. Treat the paragraph below as the intended shape and the
> paragraph after it as what an operator actually has.

The intent: on worker startup, after the local categorisation, the
worker republishes any audit events that may have been lost between
SQLite commit and NATS publish — intent rows without a matching NATS
event, completed rows without a matching `tool.result` — so the
(1)→(2) and (5)→(6) crash windows in §5.5 become invisible to
downstream consumers.

What runs instead: startup classification, and nothing else. Nothing
scans for events that were persisted but never published, so a crash
in either window leaves a permanent hole in the audit stream. The
worker's own WAL is unaffected and recovery is still correct — this
costs completeness of the audit log, not correctness of execution —
but a consumer reading the stream cannot assume it saw every event
a worker committed.

The "idempotent on `event_id`" the original design leaned on is
now enforced at publish time: daemon event publishes set `Nats-Msg-Id`
to the envelope's `event_id`, so JetStream deduplicates a republish within
its configured 120-second window. Beyond that window the **projection**
still deduplicates: its `events` table has `event_id` as its primary key
and inserts with `INSERT OR IGNORE`. That is enough for the projection and for any
consumer that folds through it, and not enough for one reading the
stream directly.

### 7.4 Operator workflow

Single-node (v1). There is no role flag: one `fqd` process plays
both roles, and that is the only shape that ships.

```console
$ fqd
factor-q runtime starting
  runtime id:       01997c4e-9b1a-7c33-8f0d-2a5b6c7d8e9f
  version:          0.0.1
  NATS:             nats://127.0.0.1:4222
  agent directory:  ./agents
  cache directory:  /home/op/.cache/factor-q
  state directory:  /home/op/.local/state/factor-q
  agents loaded:    4 (errors: 0)
  worker db:        /home/op/.cache/factor-q/worker.db
  control-plane db: /home/op/.cache/factor-q/control-plane.db
  projection db:    /home/op/.cache/factor-q/projection.db
  control plane:    v1
  worker schema:    v14
  worker:           01997c4e-9b1a-7c33-8f0d-2a5b6c7d8e9f (host: prod-1)
  in-flight:        3 (1 safe-resume, 1 safe-replay, 1 ambiguous)
  pricing entries:  62 (cache: /home/op/.cache/factor-q/pricing.json)

Runtime ready. Press Ctrl-C to stop.
  - projection consumer is materialising events into SQLite
  - trigger dispatcher is listening on fq.trigger.*
  - edge is listening on 127.0.0.1:9472
```

Two things the transcript will not show you. The `in-flight:` line is
printed only when there is something to recover — a clean boot omits
it entirely, so its absence is the normal case, not a failure to
report. And the safe-resume and safe-replay invocations are resumed
in detached tasks after this line, so "resuming" is not narrated
per-invocation; the `system.recovery` event carries the same counts
for anything that needs them after the fact.

The ambiguous one is held. `fq invocation list --status=ambiguous`
finds it, `fq invocation resume` re-drives it, `fq invocation drop`
abandons it.

Multi-node (v2) — **design, not shipped.** There is no `--role` flag
and no separate worker binary; what follows is the shape the role
boundary in §3 exists to make possible, sketched so v1 choices can be
checked against it.

```console
$ fqd --role=control-plane
[fq] role: control-plane
[fq] opening control-plane store          ✓
[fq] connecting to NATS                    ✓
[fq] waiting for workers
       w-001 registered (host: prod-1)
       w-002 registered (host: prod-2)
[fq] reconciling coordination state
       2 stale-worker invocations
       1 ambiguous
[fq] dispatcher ready
```

```console
$ fqd --role=worker --worker-id=w-001
[fq] role: worker, id: w-001
[fq] opening worker store                  ✓
[fq] connecting to NATS                    ✓
[fq] registering with control-plane        ✓
[fq] checking for in-flight invocations
       2 found
       1 safe-resume → resuming inv_abc123
       1 safe-replay → resuming inv_def456
[fq] worker ready
```

The triage verbs — `fq invocation list`, `fq workers list
--stale-only` — read the control-plane store, so under v2 they
already aggregate across the cluster without changing shape. That is
the property the role boundary buys.

## 8. Backup unit

Per role.

### 8.1 Critical artefacts

| Artefact | Role | Critical? | Backup story |
|---|---|---|---|
| `<nats_data_dir>/` | shared | **Yes** | Standard JetStream backup; snapshot the data dir or `nats stream backup`. |
| `<cache_dir>/control-plane.db` | control-plane | **Yes** | SQLite file holding coordination, schedules, archive. `sqlite3 control-plane.db ".backup target.db"`. |
| `<cache_dir>/projection.db` | control-plane | No | Derived event read model, rebuildable by replaying the NATS stream. Deliberately its own file (#262) so its delete-and-replay lifecycle never touches a backup unit. |
| `<cache_dir>/worker.db` (`worker-<id>.db` when workers split out) | per worker | **Yes** | One file per worker. Contains in-flight state and WAL. Backed up while the worker is running via SQLite online backup, or while stopped via copy. |
| `<workspaces_dir>/` (per worker) | per worker | **Yes** | Critical: workspaces are core agent state. Backed up *together* with the worker SQLite (same point-in-time) so resume sees consistent state. |
| `fqd.toml`, `agents/` | operator | n/a | Operator-managed (typically git). |

### 8.2 What this means in practice

Single-node (v1):

> Back up `<nats_data_dir>/`, `<cache_dir>/worker.db` +
> `<cache_dir>/control-plane.db`, and `<workspaces_dir>/`. Four
> artefacts; `projection.db` is derived and needs no backup.

Multi-node (v2):

> Control-plane backup: `<nats_data_dir>/` plus
> `<cache_dir>/control-plane.db`. Two artefacts.
>
> Per-worker backup: that worker's `<cache_dir>/worker-<id>.db`
> plus its `<workspaces_dir>/`. Two artefacts per worker. Each
> worker is independent; worker backups don't have to be
> coordinated with each other or with the control-plane.

### 8.3 Restore semantics

Worker SQLite + workspace dir restored to the same point-in-time
is the **strict requirement** for an in-flight invocation to
resume cleanly. Mismatched timestamps mean the WAL might
reference workspace bytes that don't exist (or vice versa),
which surfaces as ambiguous on resume.

Control-plane restore is independent of worker restores. The
control-plane projection is rebuildable from NATS; coordination
state is reconstructed from worker registration on startup;
schedules and pending waits must be backed up because they are
source-of-truth.

NATS restore: the audit log is intact whatever else fails. A
fresh control-plane against a restored NATS rebuilds its
projection automatically. A fresh worker against a restored
NATS has no in-flight state — it starts empty, picks up new
triggers, and the audit log shows the gap.

### 8.4 Cross-store divergence

If NATS, control-plane SQLite, and workers are all restored to
*different* points in time, the runtime detects divergence:

- State references invocations whose audit events don't exist:
  ambiguous; surface to operator.
- Audit events reference invocations not in any worker's state:
  treat as long-completed (matches the safe-replay category).
- Coordination claims an invocation owned by a worker, but the
  worker has no record of it: surface as orphaned.

The detection is straightforward; the resolution is operator
judgement. Cross-store-divergence is named in operator runbook
(future) as the failure mode that requires human decision.

## 9. Schema additions

### 9.1 Worker SQLite schema

```sql
-- In-flight invocation state. One row per active invocation
-- on this worker.
CREATE TABLE invocation_state (
    invocation_id   TEXT PRIMARY KEY,
    agent_id        TEXT NOT NULL,
    schema_version  INTEGER NOT NULL,
    phase           TEXT NOT NULL,              -- reducer phase
    state_blob      BLOB NOT NULL,              -- opaque to runtime
    step_index      INTEGER NOT NULL DEFAULT 0,  -- reducer step counter (not the model-turn count max_iterations gates)
    started_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL,
    terminal_at     INTEGER,                    -- set on terminal
    INDEX(agent_id),
    INDEX(terminal_at)
);

-- Tool dispatch WAL.
CREATE TABLE tool_dispatch (
    invocation_id   TEXT NOT NULL,
    tool_call_id    TEXT NOT NULL,
    tool_name       TEXT NOT NULL,
    status          TEXT NOT NULL,              -- 'intent' | 'dispatched' | 'completed'
    parameters      TEXT NOT NULL,              -- JSON
    result          TEXT,                       -- JSON; null until completed
    is_error        INTEGER,                    -- null until completed
    intent_at       INTEGER NOT NULL,
    dispatched_at   INTEGER,
    completed_at    INTEGER,
    PRIMARY KEY (invocation_id, tool_call_id),
    INDEX(status, dispatched_at)                -- for ambiguous-case query
);

-- LLM dispatch WAL.
CREATE TABLE llm_dispatch (
    invocation_id   TEXT NOT NULL,
    request_id      TEXT NOT NULL,
    model           TEXT NOT NULL,
    status          TEXT NOT NULL,
    request_payload TEXT NOT NULL,
    response        TEXT,
    cost_usd        REAL,
    intent_at       INTEGER NOT NULL,
    dispatched_at   INTEGER,
    completed_at    INTEGER,
    PRIMARY KEY (invocation_id, request_id),
    INDEX(status, dispatched_at)
);
```

### 9.2 Control-plane SQLite schema

The projection tables are unchanged by this section, and since the
three-way store split (§11) they are not in this database at all:
`events`, `invocation_summary` and `triggers` live in `projection.db`,
which is the one file of the three that can be deleted and replayed.

```sql
-- Live worker membership.
CREATE TABLE coordination_worker (
    worker_id        TEXT PRIMARY KEY,
    host             TEXT NOT NULL,
    registered_at    INTEGER NOT NULL,
    last_heartbeat   INTEGER NOT NULL,
    status           TEXT NOT NULL              -- 'alive' | 'stale' | 'shutdown'
);

-- Invocation ownership: which worker owns which invocation.
-- Source of truth for "where is X running."
CREATE TABLE coordination_invocation_owner (
    invocation_id    TEXT PRIMARY KEY,
    worker_id        TEXT NOT NULL,
    assigned_at      INTEGER NOT NULL,
    status           TEXT NOT NULL,             -- 'in_flight' | 'ambiguous' | 'completed' | 'failed'
    archive_state    TEXT NOT NULL,             -- 'not_due' | 'pending' | 'archived' | 'none'
    ended_by         TEXT,                      -- 'run' | 'drop'
    ended_at         INTEGER,                   -- the ending event's own time
    termination_requested_at INTEGER,           -- the first drop's, and its
    termination_requested_by TEXT,              --   caller and reason
    termination_reason       TEXT,
    INDEX(worker_id, status)
);
-- The row follows the run's outcome: a run's ending moves it, and
-- archive_state says separately whether the archive has reached the
-- control plane: 'none' when an operator's drop said none will come,
-- of a run with no row on its worker and none to come there (issue
-- 1070), which only a 'failed' row holds, and not for good: an archive
-- that arrives is recorded, and the run's own ending makes it
-- 'pending'. Every move is one transition table
-- (control_plane/ownership.rs), written as a compare-and-set.
-- A run's row is first written at its durable start, its first WAL
-- write: the trigger dispatcher writes it 'in_flight', under its worker
-- id, with assigned_at the run's own start, once it has marked the
-- trigger's claim, as startup recovery's restore does (issue 721). An
-- event creates a row only for a run whose start wrote none.
-- The termination record beside them (issue 1070): the fold of a
-- run's ending, or of an archive that ends it, records the run as its
-- ender, and an operator's drop of a run not ended records the drop,
-- each at the event's own time (an archive's terminal_at_ms, not its
-- hand-off's). A drop records its request beside the outcome whatever
-- the row holds, the first one only, and rewrites no ending: a run that
-- had ended keeps it. A drop's ending is provisional until its archive
-- lands: the run's own ending, or an archive saying 'completed',
-- replaces it. A drop writes no invocation_archive row; that comes only
-- from the worker's archive, with the run's state. The compare-and-set
-- compares the ender and whether a request is on record as well as the
-- pair. The record is empty on a row written before it, which reads
-- "not recorded", and such a row is taken as the run's. Checks across the
-- columns hold which status and archive state go together, and the
-- record's own rules: an ender with its time, neither on a run in
-- progress, a drop's ending only on a failed run, a request's caller and
-- reason only with its time. None refuses a row for a status this build
-- does not know. The rung that adds the record carries a row whose
-- archive state did not go with its status through with the one its
-- status implies, and logs it at error.

-- Pending external waits: approvals, time waits, webhook receivers.
CREATE TABLE pending_wait (
    invocation_id    TEXT PRIMARY KEY,
    kind             TEXT NOT NULL,             -- 'approval' | 'time' | 'webhook' | ...
    descriptor       TEXT NOT NULL,             -- JSON; kind-specific
    expires_at       INTEGER,                   -- null = no expiry
    created_at       INTEGER NOT NULL
);

-- Future-firing entries: scheduled triggers, pricing refreshes.
CREATE TABLE schedule_entry (
    id               TEXT PRIMARY KEY,
    kind             TEXT NOT NULL,
    fire_at          INTEGER NOT NULL,
    payload          TEXT NOT NULL,
    INDEX(fire_at)
);

-- Completed-invocation archive: migrated from workers on
-- `invocation.archived` event consumption.
CREATE TABLE invocation_archive (
    invocation_id    TEXT PRIMARY KEY,
    agent_id         TEXT NOT NULL,
    final_phase      TEXT NOT NULL,             -- 'completed' | 'failed'
    final_state_blob BLOB NOT NULL,
    started_at       INTEGER NOT NULL,
    terminal_at      INTEGER NOT NULL,
    archived_at      INTEGER NOT NULL,
    INDEX(agent_id, terminal_at),
    INDEX(archived_at)                          -- for retention sweep
);
```

Schemas are sketches. Final shapes during implementation may
add columns; the *contract* (PK choice, indexes for recovery
and retention sweep) is committed.

### 9.3 New event types

`tool.dispatched` joins the canonical event sequence between
`tool.call` and `tool.result`:

```text
triggered → llm.request → llm.dispatched → llm.response (cost on envelope)
          → tool.call  → tool.dispatched → tool.result
          → ... → completed
          → invocation.archived  (after worker hand-off)
```

Today's schema uses `tool.call` (≈ intent) and `tool.result` (≈
completed). Adding `tool.dispatched` is non-breaking; existing
consumers ignore unknown events. Same for `llm.dispatched`
between `llm.request` and `llm.response`.

After the envelope refactor (see
`docs/plans/closed/2026-05-15-event-envelope-refactor.md`),
cost rides on the `llm.response` envelope rather than as a
separate event; the canonical sequence shortens by one event
per LLM turn.

`invocation.archived` is a new event published by a worker once
it has determined an invocation is terminal and is ready to hand
off the final state. The control-plane archive consumer reads
this event and writes the archive row, then publishes
`invocation.archive_acked` so the worker can delete its local
state.

### 9.4 New CLI commands

| Command | Role | Purpose | Shipped as |
|---|---|---|---|
| `fq recover` | control-plane | Triage ambiguous invocations interactively, across the cluster. | Never built under this name. Triage is `fq invocation list --status=ambiguous`, then `resume` or `drop`. |
| `fq invocation list` | control-plane | Enumerate non-terminal invocations cluster-wide. | As designed, plus `--status` and `--include-archived`. |
| `fq invocation drop <id>` | control-plane | Force-terminate; retains audit trail. | As designed. |
| `fq invocation show <id>` | control-plane | Show full state for one invocation. | As designed. |
| `fq workers list` | control-plane | List registered workers and status. | As designed. |
| `fq workers stale` | control-plane | List workers whose heartbeat has lapsed. | Folded into `fq workers list --stale-only` rather than given its own verb. |

The interactive-triage verb is the one row that did not survive
contact. What replaced it is not a rename: `fq invocation resume`
completes each stuck dispatch with a durable interrupted result and
re-drives the invocation (§4.4), which is a different and more
honest operation than a triage prompt.

`fqd` startup gains the in-flight summary block from §7.4. It is
printed unconditionally by the single process, not keyed off a role —
there is no role flag.

## 10. Implementation order

The first slice — a build sequence that exercises the contract
end-to-end on single-node before touching the multi-node split.

1. **Internal role split inside `fq-runtime`.** Introduce
   `control_plane` and `worker` modules. v1 ships as one
   process; the boundary is a Rust trait, not a network
   boundary. Same SQLite file, schema split between the two
   table classes.
2. **Worker schema migration.** Create `invocation_state`,
   `tool_dispatch`, `llm_dispatch`. Update `ProjectionStore` (or
   a new `WorkerStore`) to manage them.
3. **Control-plane schema migration.** Create
   `coordination_*`, `schedule_entry`, `pending_wait`,
   `invocation_archive`. Existing projection tables unchanged.
4. **Three-state WAL writes in `ReducerRunner`.** Persist
   `intent` / `dispatched` / `completed` around tool dispatch.
   Same for LLM calls. New events emitted alongside.
5. **Persist reducer state on every step boundary.** `state_blob`
   updated synchronously alongside WAL transitions.
6. **Worker recovery path.** Categorise in-flight invocations on
   restart; auto-resume safe categories.
7. **Control-plane recovery path.** Reconcile coordination state
   on restart; subscribe to `invocation.ambiguous`,
   `invocation.archived`.
8. **Worker → control-plane archive hand-off.** Worker emits
   `invocation.archived`; control-plane consumes and writes
   archive row; control-plane publishes
   `invocation.archive_acked`; worker deletes its local row.
9. **`fq recover` and `fq workers` commands.** Interactive
   triage on the control-plane.
10. **Retention sweep.** Background task on the control-plane
    that deletes archive rows past the configured age.

Each step is independently demonstrable. Steps 1–6 deliver the
correctness contract for single-node. Steps 7–9 deliver the
operator surface. Step 10 makes it bounded.

All ten landed. Two arrived in a different shape than the list
anticipated: step 9's triage verb became `fq invocation
resume`/`drop` rather than an interactive `fq recover` (§9.4), and
the stores of steps 2 and 3 ended up in three separate files rather
than one (§11.2). Step 10's sweep is the retention task described in
§5.3.

## 11. v1 to v2 evolution path

What changes when an operator splits the deployment.

### 11.1 What stays the same

- All contracts (§4).
- All schemas (§9). Every store's schema already exists in v1,
  and since the #262 split each store already lives in its own
  file (`worker.db`, `control-plane.db`, `projection.db`).
- The reducer harness, the event bus shape, the audit log
  semantics.
- All event types.

### 11.2 What changes

- **Process boundary.** v1's `fqd` becomes
  `fqd --role=control-plane` or `fqd --role=worker`
  (or `--role=both` for compatibility).
- **SQLite split — done (#262), one file per store.** Landed
  ahead of v2 as `worker.db`, `control-plane.db` and
  `projection.db` — three files, not the two originally
  sketched here: the projection's delete-and-replay lifecycle
  is exactly what the split exists to separate from the
  source-of-truth stores, so it gets its own file rather than
  riding inside `control-plane.db`.
  `fq_runtime::db::split_legacy_events_db` migrates a leftover
  single-file `events.db` (crash-safe; the original is retired
  as `events.db.pre-split`). v2's remaining piece is renaming
  `worker.db` to `worker-<id>.db` when workers move to their
  own processes.
- **NATS coordination becomes load-bearing.** v1 has trivial
  coordination (one node claims itself). v2 has real worker
  registration, invocation ownership, ambiguous-case
  propagation.
- **Workspace dir per worker.** v1 has one. v2 has N, each
  worker's own.

### 11.3 What v1 must commit to to not block v2

- Invocation IDs are globally unique (already true).
- Workers and control-plane communicate through NATS for the
  invocation lifecycle in v1 too, so the paths that matter would
  work across processes unchanged.
- The trigger dispatch path goes through the control-plane
  module even on a single-node deployment.
- The role boundary is a convention, **not a build-time
  guarantee.** `WorkerStore` and `ControlPlaneStore` are both
  `pub`, and nothing stops one role's code from opening the
  other's store. At least one path already does:
  `reconcile_terminal_owners`, run once at startup, reads the
  control-plane store and writes the worker store in the same
  function. It exists to repair worker rows left live by operator
  transitions made before the running binary was deployed — a real
  need, and one that has no NATS expression today.

  This is worth naming rather than glossing, because the whole
  argument for v1's role split is that v2 lifts the worker out
  without redesigning contracts. Every in-process crossing is one
  more thing that lift has to replace. Module visibility would make
  the count checkable; today it is a thing you have to grep for.

  Trigger dispatch has one of these crossings too (added
  2026-11-11): the dispatcher learns that an invocation has durably
  started through `DurableStart`, a one-shot channel handed across
  the `Worker` trait, and marks the trigger's claim row when it
  fires. What the lift has to replace there is set out in
  [ADR-0032](../../adrs/accepted/0032-exactly-once-trigger-dispatch.md#3-the-window-between-claim-and-durable-start).

  Startup recovery adds another, with an ordering requirement
  (added for [#959](https://github.com/bricef/factor-q/issues/959)).
  The worker scans its WAL into a `DurableStartReport`, every
  invocation it holds in flight or finished and not yet archived, and
  `TriggerClaims::recover` writes it straight into the control-plane
  store, marking `durably_started` every `claimed` trigger claim whose
  invocation the report holds or the control plane's ownership table
  records ([#967](https://github.com/bricef/factor-q/issues/967)).
  The worker side reads only its own store and the control-plane side
  reads only the report and its own store, but the hand-over is a
  direct write, not a message. It has to land before the dispatcher
  consumes a trigger, or a redelivery or a replay can adopt the claim
  of an invocation that has already started and start it a second
  time. That order is held by type: the dispatcher's
  claim-installing constructors take only the `TriggerClaims` that
  `recover` returns. Lifted across a process boundary, the report
  becomes a message, the §7.1 step 8 report, which then has to be
  durable, and the order becomes "do not adopt a claim while its
  holder's report can still arrive".

  Settling a copy of a trigger that meets the dispatcher's own claim
  adds a third (added for
  [#967](https://github.com/bricef/factor-q/issues/967)): once no copy
  of the trigger is handling the claim, the dispatcher asks the worker,
  through `Worker::wal_run`, whether its WAL holds the run the claim
  names, and then reads the run's ownership row in its own store. The
  question is an in-process call the worker answers from its own store.
  Lifted across a process boundary it becomes a request that can fail
  or time out; the dispatcher already reads a failed answer as "cannot
  tell" and leaves the claim as it is, so a worker that cannot answer
  never makes it start a run twice. What the lift has to keep is the
  order: the worker's answer before the ownership row, so a run archived
  between the two reads is still found. The dead-letter watch asks the
  same question, through the dispatcher, before it calls a trigger
  exhausted, and holds its verdict on the same failed answer rather than
  write a dead letter that could be false.
- The per-store files are fixed names under the cache directory
  (`fq_runtime::db::RuntimeDbPaths`), so the roles are already
  physically separate (#262). A per-role `state_db` config
  override (placing a role's file elsewhere) stays open as a
  follow-up; it is no longer a v2 blocker.

## 12. What this doc leaves open

| Open | Why deferred |
|---|---|
| Per-agent durability mode opt-in | v1 is sync-only; opt-in async is a v3 addition. |
| Encryption-at-rest for state | Operator-handled via disk encryption in v1; named for future ADR. |
| Right-to-delete tooling beyond `fq invocation drop` | No regulatory requirement at this stage; named for future. |
| Schema migration framework | Refuse-and-flag in v1; build a migration path once the schema stabilises. |
| Ownership-transfer-on-failure (invocation migration between workers) | Workspace-locality forbids it without shared workspace storage. v3 concern. |
| Shared workspace storage (NFS / object-store-backed) | v1/v2 use local workspaces. v3 if working set caps single-node disk. |
| HA control-plane | Single control-plane in v2; HA pair is a follow-up. |
| Workload-class-based scheduling preferences | Scheduler picks any healthy worker in v2; agent-declared preferences (CPU-heavy, GPU, etc.) are a follow-up. |
| Idempotency-key opt-in for cooperating tools | Additive, post-v1. The WAL contract works without it. |
| Approval-gate UI / signal mechanics | The shape (`pending_wait` table) is committed; the user-facing approval flow is a separate design. |

## 13. What this is not

- **Not a complete recovery story for all crash modes.** The
  contract handles process crash and worker host loss. Disk
  corruption, partial NATS data loss, simultaneous-store
  divergence on restore are operator-recovery concerns named
  in §8.4 but not solved here.
- **Not a horizontal-scale-of-state design.** State stays
  per-worker; multi-node scales by adding workers, not by
  distributing any single invocation's state.
- **Not a permission or access-control story.** Single-tenant,
  single-operator assumption; multi-operator deployments need
  a separate design.
- **Not a replacement for the requirements doc.** Read both;
  this one commits, that one surveys.

## Cross-references

- Requirements: [`data-architecture-requirements.md`](./data-architecture-requirements.md)
- Tool idempotency constraint: requirements §4.1
- Event bus accepted decision: [`ADR-0011`](../../adrs/accepted/0011-event-bus-and-persistence.md)
- Memory-as-MCP-services scope boundary: [`ADR-0013`](../../adrs/accepted/0013-memory-as-mcp-service.md)
- Reducer harness (load-bearing consumer of state persistence): [`reducer-harness.md`](../../guide/reducer-harness.md)
- Boundary design (why the reducer is a clean fit for this WAL): [`wasm-boundary-design.md`](../aspirational/wasm-boundary-design.md)
- Vision and Q200 north star: [`VISION.md`](../../../VISION.md)
