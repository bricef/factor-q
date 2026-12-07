# Milestones

A milestone is a state the project reaches, with a test that says it has
been reached. This file says what each one means and why it exists. The
GitHub [milestones](https://github.com/bricef/factor-q/milestones) hold the
issues and show the progress; this file holds the meaning.

For what runs today, see [STATUS.md](STATUS.md). For where the project is
going and why, see [VISION.md](VISION.md).

## How milestones are used

- **A milestone has an exit.** Each one below says what is true when it is
  reached, as something that can be checked. A theme with no exit is a
  label, not a milestone.
- **An issue belongs to the milestone whose exit needs it.** GitHub allows
  an issue one milestone. An issue that no milestone's exit needs has none,
  and that is the normal case: most open issues are in no milestone.
- **A milestone is closed when its exit holds.** One that is dropped
  because the plan moved is closed too, and says "retired" in its
  description; it is listed under [Retired](#retired) below.
- **Plans describe the work; milestones say where it gets to.** Each
  milestone names the plan or review it comes from. A plan sequences the
  work and records what happened ([docs/plans](docs/plans/README.md)); the
  milestone is the state at the end of it.
- **This file and GitHub change together.** Adding, renaming, re-scoping or
  closing a milestone changes its section here in the same pull request.
  The GitHub description is one paragraph; this file is the longer account.
  Issue lists and counts are not copied here, because they go stale: follow
  the link to the milestone.

## The sequence

The active track is **production readiness**, set out in the
[2026-09-03 review](docs/reviews/2026-09-03-production-readiness-review.md)
as six phases, numbered 0 to 5. Phases 0 and 1 were finished in September
2026, before the project used milestones for this track. Phase 2 was
finished on 2026-11-21, and the first tagged release, `v0.0.1`, was
published on 2026-11-26. The next milestone is `v0.1.0`, decided on
2026-12-07: the rest of Phase 4. After it, the proving run (Phase 5) runs
on `v0.1.0`, and the graph executor's two-node vertical is expected next.

| Milestone | State | Comes after |
|---|---|---|
| [v0.1.0](#v010-safe-to-run-safe-to-upgrade) | Open, decided 2026-12-07 | `v0.0.1` (reached 2026-11-26) |
| [Production readiness, Phase 3](#production-readiness-phase-3-bounded-growth-and-operable-state) | Not started, not scheduled | Not decided; growth is measured during the proving run on `v0.1.0` |
| [M1 Net zero](#m1-net-zero-loop-instrumentation-and-reliability) | In progress | M0 (met 2026-07-20) |
| [Storage M3–M5](#storage-m3m5-extraction-embedding-service-wiring) | Parked | Not decided |
| [Security, isolation and guardrails](#security-isolation-and-guardrails) | Parked | Not decided |
| [Beta gate](#beta-gate) | Standing gate | Nothing; it fills as alpha goes on |

Five milestones have been [reached](#reached), most recently Phase 2 and
`v0.0.1`, and one has been [retired](#retired). Some planned work has
[no milestone yet](#planned-with-no-milestone-yet).

One name is used for two things. "Phase 2" in this file means Phase 2 of
the production-readiness review. The older product plan
([MCP, memory and skills](docs/plans/active/2026-04-11-phase-2-mcp-and-memory.md))
is also called Phase 2; its remaining work is the storage milestone below
and the Memory and Skills services after it.

## Open milestones

### v0.1.0: safe to run, safe to upgrade

[GitHub milestone](https://github.com/bricef/factor-q/milestone/12)

**Purpose.** The second tagged release, and the one the proving run uses.
`v0.0.1` was the first run of the release machinery and promised nothing
beyond pre-alpha. `v0.1.0` is meant to be safe to run and safe to
upgrade: its edge tokens expire, an upgrade that changes a store schema
cannot wedge an instance that deploys itself, what a release publishes is
complete, pinned and attested, and no open issue loses a spend figure.

**Where it comes from.** Phase 4 of the
[production-readiness review](docs/reviews/2026-09-03-production-readiness-review.md),
release engineering, which ends by cutting `v0.1.0`. The maintainer
decided its scope on 2026-12-07, and folded in the deploy and upgrade
issues and the open issues that lose or misreport a spend figure, by his
rule that no spend figure is lost. As decided, it holds:

- [#404](https://github.com/bricef/factor-q/issues/404): edge tokens
  expire and can be revoked. Decided on 2026-12-07: an admin token lives
  30 days and a scoped one 24 hours, a client refreshes its own token
  when 7 days or less remain, every threshold is configurable (expiry can
  be turned off for tests and CI), revocations live in the control-plane
  store, and restoring a backup says plainly that it loses later
  revocations and offers a command to carry them across. Its design is
  being written as a draft ADR, which the maintainer accepts before it is
  built.
- [#752](https://github.com/bricef/factor-q/issues/752),
  [#1150](https://github.com/bricef/factor-q/issues/1150) and
  [#1151](https://github.com/bricef/factor-q/issues/1151): an upgrade that
  changes a store schema is safe on an instance that deploys itself, a
  rollback cannot wedge it, and the store records what each schema step
  changed. The first waits on the maintainer's choice of option, and the
  second on his choice of approach.
- [#1183](https://github.com/bricef/factor-q/issues/1183): a tagged
  release publishes container images, and the dogfood instance can deploy
  a release tag. Today it can deploy only `main`.
- [#1184](https://github.com/bricef/factor-q/issues/1184): workflow
  actions pinned by commit, and release provenance.
- [#1185](https://github.com/bricef/factor-q/issues/1185): the dashboard
  and the adapters in the release bundle.
- [#1017](https://github.com/bricef/factor-q/issues/1017),
  [#1167](https://github.com/bricef/factor-q/issues/1167),
  [#1169](https://github.com/bricef/factor-q/issues/1169) and
  [#1176](https://github.com/bricef/factor-q/issues/1176): the open issues
  that lose or misreport a spend figure.

Three of the review's other Phase 4 items were done earlier: the release
build from the tested lockfile (`--locked`) shipped with `v0.0.1`, the
container image fixes came with the compose stack in September 2026
([PR #588](https://github.com/bricef/factor-q/pull/588)), and the written
security posture is [SECURITY.md](SECURITY.md)
([#401](https://github.com/bricef/factor-q/issues/401)). The GitHub
milestone holds the current list of issues.

**Reached when** `v0.1.0` is tagged, installed from binaries on a host
that never had the source, with the smoke suite passing there, and
published. This is the review's exit for Phase 4.

**State.** Open since 2026-12-07. The token design
([#404](https://github.com/bricef/factor-q/issues/404)) was decided that
day, and its draft ADR is being written. Only the safe upgrade and
rollback across a schema change
([#752](https://github.com/bricef/factor-q/issues/752), with
[#1150](https://github.com/bricef/factor-q/issues/1150)'s approach) still
waits on a decision.

**What comes after.** The proving run, Phase 5 of the review, runs on
`v0.1.0`: thirty days of the dogfood instance on the tagged release with
no intervention caused by a runtime defect. The graph executor's two-node
vertical is expected after `v0.1.0`. Phase 3 is not scheduled: growth is
to be measured during the proving run.

### Production readiness, Phase 3: bounded growth and operable state

[GitHub milestone](https://github.com/bricef/factor-q/milestone/10)

**Purpose.** The stores and streams stop growing without bound, and the
instance can be backed up, restored and watched. Today several tables and
streams grow for the life of the instance, there is no restore drill, and
nothing exports a metric.

**Where it comes from.** Phase 3 of the
[production-readiness review](docs/reviews/2026-09-03-production-readiness-review.md):
retention for the write-ahead log and the ownership table, size limits on
the streams, backups with a restore that has been run once, a post-deploy
health gate with rollback, one metrics endpoint with one alert, and a
decision on how long the event trail lives.

**Reached when**, in the review's words: the worker and control-plane
databases are flat over a seven-day dogfood window; a restore from backup
on a clean host boots and answers `fq status`; the alert has fired once in
a drill.

**State.** Not started, and not scheduled. When the maintainer chose what
follows Phase 2, on 2026-12-07, he chose
[`v0.1.0`](#v010-safe-to-run-safe-to-upgrade), and growth is to be
measured during the proving run on it. The milestone holds the issues placed in it so far; most of the review's
items have no issue yet.

### M1 Net zero: loop instrumentation and reliability

[GitHub milestone](https://github.com/bricef/factor-q/milestone/3)

**Purpose.** [VISION.md](VISION.md) defines M1 as net zero: for every day
of maintainer effort, a day of work comes out. That cannot be argued; it
has to be measured. This milestone is the measuring, and the reliability
of the autonomous loop being measured.

**Where it comes from.** The milestone ladder in [VISION.md](VISION.md),
and the
[measurement instrument plan](docs/plans/active/2026-09-17-measurement-instrument.md),
which sequences five deliverables: the attempt ledger, the objective
diagrams and measures, the human-entered primitives, the trajectory plot,
and the weekly report.

**Reached when** the question "are we at net zero?" has a measured answer:
all five deliverables exist, and the loop runs without routine rescue, so
that what is measured is the system and not the maintainer holding it up.
This milestone is the instrument and not the result. Whether the answer is
yes is M1 itself.

**State.** In progress. The ledger, the measures and the human-entered
primitives are on `main`; the trajectory plot and the weekly report are
not built.

### Storage M3–M5: extraction, embedding, service wiring

[GitHub milestone](https://github.com/bricef/factor-q/milestone/5)

**Purpose.** The storage and vector foundation that the Memory and Skills
services are built on. M1 (content-addressed store, index, garbage
collection) and M2 (access control) are done. What remains is extraction
(M3), embedding and retrieval (M4), and the service wiring and SDK (M5).

**Where it comes from.** The
[storage and vector foundation plan](docs/plans/active/2026-06-27-storage-vector-foundation.md).

**Reached when** M3, M4 and M5 are done by that plan's own criteria.

**State.** Parked. The production-readiness review held this track until
Phase 2 was done. Phase 2 is done, and the track is still not scheduled:
the next milestone is `v0.1.0`, and the graph executor's vertical is
expected after it. The milestone also carries the design review of the
store's operator surface, which has to come before the store gets a
registry of its own: that was the last phase of the registry work and was
sequenced with M5.

### Security, isolation and guardrails

[GitHub milestone](https://github.com/bricef/factor-q/milestone/6)

**Purpose.** What an agent declares it may reach is enforced and not
advisory: network egress, the filesystem and process boundary, and the
secrets and spend that pass through it.

**Where it comes from.** [SECURITY.md](SECURITY.md) is the posture and the
risk register.
[ADR-0010](docs/adrs/accepted/0010-agent-execution-isolation.md) is
container isolation, accepted and unbuilt.
[ADR-0037](docs/adrs/draft/0037-isolation-sequenced-after-graph-execution.md),
a draft, holds isolation until the graph executor's first pass.

**Reached when** its four issues are settled: the egress proxy and
container isolation built, and secret redaction and cost control at the
trigger boundary each either built or decided against.

**State.** Parked, in a known order. The review named the egress proxy as
the first item after Phase 2; it is not scheduled yet. Container isolation
waits on the graph executor. The other two await decisions.

This is the least sharply defined milestone here. It has no single test,
and its items become due at different times. It should be split or
restated when the egress proxy is scheduled.

### Beta gate

[GitHub milestone](https://github.com/bricef/factor-q/milestone/8)

**Purpose.** A record of the things accepted during alpha for speed or for
ease of debugging that must not survive into beta.

**Reached when** the milestone is empty. Alpha ends then.

**State.** A standing gate and not a work package. An issue is added each
time such a trade-off is made, so it is expected to grow before it
shrinks.

## Reached

### Graph Readiness

[GitHub milestone](https://github.com/bricef/factor-q/milestone/1),
closed 2026-07-23.

Seven structural and durability items cleared in July 2026 ahead of the
graph executor work: one name for each event variant, the
parent-directory fsync, a sequence column on the write-ahead log,
agent-declared task outcomes, the decision on
[ADR-0006](docs/adrs/accepted/0006-registry-first-api.md), a stated
lifetime for the event trail, and lifecycle exits that are no longer
silent.

Its purpose was not written down at the time. This account is
reconstructed from its contents.

### Registry-first API + daemon/CLI split (ADR-0006 + ADR-0031)

[GitHub milestone](https://github.com/bricef/factor-q/milestone/4),
reached 2026-08-26.

One registry of operations, with the command line, the authenticated edge
and the dashboard derived from it, and the `fq` client split from the
`fqd` daemon
([ADR-0006](docs/adrs/accepted/0006-registry-first-api.md),
[ADR-0031](docs/adrs/accepted/0031-daemon-cli-split.md)). The date is when
its
[plan](docs/plans/closed/2026-07-20-registry-and-split-execution.md)
closed.

The plan's last phase, a registry for the store, was sequenced with
storage M5 and moved to the storage milestone with its prerequisite.

### Exactly-once trigger dispatch (ADR-0032)

[GitHub milestone](https://github.com/bricef/factor-q/milestone/2),
reached 2026-11-11.

A trigger starts its work once. The design is a durable claim on each
trigger delivery
([ADR-0032](docs/adrs/accepted/0032-exactly-once-trigger-dispatch.md),
accepted), and both July 2026 incidents, in which one trigger produced
several runs, replay green against a real broker. Its
[plan](docs/plans/closed/2026-07-18-exactly-once-trigger-dispatch.md)
closed the same day.

When the design was accepted, the code had five gaps it knowingly left
open. They, and the other work that followed the decision, were part of
[Phase 2](#production-readiness-phase-2-the-record-is-trustworthy), and all
five are closed; [STATUS.md](STATUS.md#the-five-gaps-adr-0032-listed-and-how-each-closed)
records how.

### Production readiness, Phase 2: the record is trustworthy

[GitHub milestone](https://github.com/bricef/factor-q/milestone/9),
reached 2026-11-21, closed 2026-12-07.

What the event log, the write-ahead log and the stores say happened is
what happened. Phases 0 and 1 had made the daemon safe to leave running
and hard to wedge. This phase was about the record it keeps: an outcome
that is decided is never lost, a trigger starts its work once, a resumed
run replays what it should, one oversized result cannot stop an
invocation or its archive, and a store is never left half-upgraded.

It was Phase 2 of the
[production-readiness review](docs/reviews/2026-09-03-production-readiness-review.md),
ten items. The work found more than the review listed, and those findings
were added as they were confirmed: serialised schema migrations for both
stores, the gaps the exactly-once design record leaves open, a drain that
could lose a trigger, and the size of the archive event. One item, sending
only the new part of the conversation in each `llm.request`, was deferred
to Phase 3 by decision.

Its exit was every issue in the milestone closed, with these holding on
`main`: crash tests for a lost `completed` publish, a resume after
sampling, and an oversized tool output, all green; both July 2026
incidents replayed against a real broker, green
(`tests/july_incident_replay.rs`); and the dependency audit green, on
every merge and on the daily run. The last of its 46 issues closed on
2026-11-21. The running history, the decisions and the exit criteria as
amended are in the comments on
[#410](https://github.com/bricef/factor-q/issues/410). What the phase
changed, and what it leaves open, is in
[STATUS.md](STATUS.md#production-readiness-phase-2-what-it-changed).

The review parked the storage track, Memory and Skills, the multi-node
work and container isolation until this phase was done, because none of
them makes the record harder to lose. The one exception it named is the
egress proxy, as the first item after this phase. None of them is in
[`v0.1.0`](#v010-safe-to-run-safe-to-upgrade); of the parked work, only
the graph executor's vertical is expected, after `v0.1.0`.

### v0.0.1: first tagged release

[GitHub milestone](https://github.com/bricef/factor-q/milestone/11),
reached 2026-11-26, closed 2026-12-07.

The first release cut from a tag. Before it, the only published artefacts
were the rolling `main-latest` builds, and the release workflow had never
run. It came from the maintainer's stated next steps after Phase 2,
recorded on 2026-11-12: review every open bug for whether it still
describes the code after Phase 2, then mint the tag.

Both steps were done in order. On 2026-11-25, 76 open issues were
re-checked against `main` and 4 were closed; the result is a comment on
[#977](https://github.com/bricef/factor-q/issues/977). The maintainer then
chose the bugs that blocked the release, all fixed before the tag:
[#1108](https://github.com/bricef/factor-q/issues/1108) and
[#1168](https://github.com/bricef/factor-q/issues/1168) (a model call's
cost lost from the event stream when its event's publish was lost), and
[#1040](https://github.com/bricef/factor-q/issues/1040) (an MCP resource
read during setup with no timeout). On 2026-11-26
[`v0.0.1`](https://github.com/bricef/factor-q/releases/tag/v0.0.1) was
tagged at `bba392cd`, built by `release.yml` on its first run for three
platforms, installed with `install.sh` on a fresh container that never had
the source, where the smoke suite passed, and published.

It was decided on 2026-11-25
([#978](https://github.com/bricef/factor-q/issues/978)) that `v0.0.1` is
the first run of the release machinery and promises nothing beyond
pre-alpha, and that the review's Phase 4 still ends by cutting `v0.1.0`.
The one Phase 4 item `v0.0.1` waited for was a release build from the
tested lockfile (`--locked`). The rest of Phase 4 is
[`v0.1.0`](#v010-safe-to-run-safe-to-upgrade).

## Retired

### Observability floor

[GitHub milestone](https://github.com/bricef/factor-q/milestone/7),
retired 2026-11-12, not reached.

It stood for structured logs, metrics and alerting. The
production-readiness review placed its one remaining issue, a metrics
endpoint with a consumer-lag alert, in
[Phase 3](#production-readiness-phase-3-bounded-growth-and-operable-state),
and the issue moved there. Stuck-invocation detection was delivered under
it. The wider floor is still unbuilt, as [STATUS.md](STATUS.md) says.

## Planned, with no milestone yet

A milestone is opened when the work is next, not before.

- **Production readiness, Phase 5: the proving run.** Thirty days of the
  dogfood instance on [`v0.1.0`](#v010-safe-to-run-safe-to-upgrade) with
  no intervention caused by a runtime defect, as the
  [review](docs/reviews/2026-09-03-production-readiness-review.md) defines
  it. It starts once `v0.1.0` is published and the instance runs it.
- **The graph executor.** The
  [two-node vertical](docs/plans/active/2026-07-07-graph-executor-two-node-vertical.md)
  is the first multi-agent work
  ([ADR-0007](docs/adrs/accepted/0007-inter-agent-communication.md)) and
  the first step towards M2 in [VISION.md](VISION.md). The maintainer
  expects it after `v0.1.0`. Until then it is held, with its exit
  conditions tracked on
  [#414](https://github.com/bricef/factor-q/issues/414).
- **Memory and Skills.** The services built on the storage milestone,
  from the
  [MCP, memory and skills plan](docs/plans/active/2026-04-11-phase-2-mcp-and-memory.md).
