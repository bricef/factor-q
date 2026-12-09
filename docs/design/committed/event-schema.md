# Event Schema

This document specifies the event schema emitted by the factor-q runtime. It covers the three structural layers of every event (envelope, payload, annotations), per-event-type payloads, subject hierarchy, and the design rationale for each choice.

Events are the primary observability and audit surface of factor-q. Every meaningful action in the system is an event, published to NATS JetStream, and later projected into SQLite for querying.

**Schema version: 3** — see the [v2 → v3 changelog](#changelog-v2--v3), and [v1 → v2](#changelog-v1--v2) below it.

## The three-layer model

Every event has three structurally distinct layers, each with different write permissions, read audiences, and rules. The rationale lives in `docs/design/aspirational/inter-node-contracts-and-event-layers.md` and ADR-0016; the table below summarises:

| Layer | Written by | Read by | Mutability |
|---|---|---|---|
| Envelope | Runtime | Everyone | Immutable, closed schema |
| Payload | Producing agent | Consuming agents | Validated against producer + consumer schemas |
| Annotations | **Runtime today** (agent write path not built — see below) | Humans, meta-agents, learning loop | **Never read by consuming agents** |

The on-the-wire JSON shape:

```json
{
  "envelope": { "...closed system metadata..." },
  "payload":  { "...typed contract between graph nodes..." },
  "annotations": { "notes": "...", "confidence": 0.7 }   // omitted when empty
}
```

The three layers are separate JSON keys (not flattened) so the trust boundary is structurally enforced.

## Envelope

Closed schema — if a new field is needed, the runtime grows. Producing agents do not touch the envelope; the runtime stamps it.

| Field | Type | Purpose |
|---|---|---|
| `schema_version` | `u32` | Always `3`. Monotonic version of the envelope shape. |
| `event_id` | `string` (UUID v7) | Globally unique event identifier. UUID v7 gives time-ordered IDs. |
| `parent_event_id` | `string` (UUID v7), optional | The previous event in this invocation, if any. Omitted on the `triggered` event, on system events, and on the first event of a recovery re-emit. |
| `trace_id` | `string` (UUID v7) | Trace correlation id. Equal to `invocation_id` for now; reserved as a separate field so multi-invocation traces (graph workflows spanning multiple invocations) can be stitched together later without a wire-format change. |
| `agent_id` | `string` | Which agent this event belongs to. The sentinel value `"system"` is used for runtime-lifecycle events. |
| `invocation_id` | `string` (UUID v7) | Groups events from a single agent invocation. The primary key for grouping in projections and CLI queries. |
| `schema_id` | `string` | Stable identifier for the payload schema, e.g. `"factor-q/triggered@1"`. Versioned from day one so payloads can evolve without becoming an archaeological dig. |
| `timestamp` | `string` (RFC3339 with nanoseconds) | When the event was generated. |
| `cost` | object, optional | Cost metadata for cost-bearing events (today: `llm.response`, and `llm.failure` where the provider's usage was recoverable). See [Cost metadata](#cost-metadata) below. |

### Rationale

- **`parent_event_id` for happens-before reconstruction.** The projection (and any future replay or graph runtime) reconstructs causal order from the envelope chain rather than timestamps. Two events generated in the same nanosecond have unambiguous ordering; clocks across machines do not need to be tightly synchronised.
- **`trace_id` as a separate field even when redundant.** It lets multi-invocation graph traces land later without a wire-format change.
- **`schema_id` per payload variant.** Payloads will evolve. Versioned ids let consumers degrade gracefully (or refuse) when the producer is ahead.
- **`cost` on the envelope, not as its own event.** Cost is system-level accounting, not part of the typed contract between graph nodes (ADR-0016 §7). Riding on the envelope means one publish per LLM response instead of two, and consumers can filter on `envelope.cost IS NOT NULL` instead of subscribing to a separate subject.

### Cost metadata

When present (on `llm.response` events, and on the `llm.failure` events that bill), `envelope.cost` has:

```json
{
  "call_id": "0198f2a1-4c3b-7d21-9e88-5a0b1c2d3e4f",
  "model": "claude-haiku",
  "input_tokens": 1234,
  "output_tokens": 567,
  "cache_read_tokens": 0,
  "cache_write_tokens": 0,
  "reasoning_tokens": 402,
  "input_cost": 0.000308,
  "output_cost": 0.000710,
  "total_cost": 0.001018,
  "cumulative_invocation_cost": 0.004523,
  "cumulative_agent_cost": 0.127890,
  "origin": { "kind": "agent_turn" },
  "reported_cost": 0.001075,
  "pricing_table": "litellm-main@3f9a1c0b2d4e"
}
```

All currency amounts are USD. `origin` mirrors the payload field of the
same name (`agent_turn`, or `sampling` / `elicitation` naming the MCP
server that asked): sampling spend is attributable to its server and
still counts toward the invocation total, which needs both facts on the
one record.

`reasoning_tokens` is the share of `output_tokens` the model spent thinking rather than speaking. It is carried here because the cost record is where anyone looks to ask what a call cost, and for a reasoning-first model that split is most of the answer — it was previously invisible in the cost data entirely. **It changes no figure**: reasoning is already inside `output_tokens`, so `output_cost` and `total_cost` are what they always were, and the pricing table is deliberately not told about it. **Absent where the provider does not report the split** — Anthropic never does — and present, as `0`, where a provider reported that none were spent. The two are different facts and stay distinguishable downstream: the projection stores NULL against `0`, `fq costs` prints `n/a` against `0`, and `--json` says `null` against `0` ([#536](https://github.com/bricef/factor-q/issues/536)). Read an absent key as "not reported", never as "no thinking happened".

`reported_cost` is what the provider itself said the call cost — the billed figure OpenRouter returns on every response as `usage.cost`, its own fee and any cache discount included. **It changes no figure either**: `total_cost` is what the runtime's pricing table computed, because budgets are enforced on a rate known before the call, and that is the number every sum and ceiling reads. `reported_cost` is the number to reconcile that against. **Absent where the provider reported nothing** — the native Anthropic, OpenAI and Gemini wires carry no cost — which is not `0`; a free model through OpenRouter reports `0`.

`pricing_table` names the accepted pricing table that produced the figures above — `<source>@<digest12>`, the short form of the provenance the run's `system.startup` event carries in full ([#735](https://github.com/bricef/factor-q/issues/735)). The cost-retention principle keeps spend figures indefinitely, and a figure nobody can attach to a price list is a number rather than a record; the same string is projected onto the cost row, which outlives the event under the retention sweep. **Absent where the table carried no provenance** — a test fixture, or a daemon serving an empty table — which is never a claim about the figures themselves.

### How a reader treats the version

`schema_version` is read before anything else on the envelope, and it decides whether the rest is read at all ([#409](https://github.com/bricef/factor-q/issues/409)). A reader carries the set of versions its deserialisers parse — `SUPPORTED_SCHEMA_VERSIONS` in `fq-ops`, today exactly `{3}` — and `Event::from_wire` is the one way bytes off the bus become an event. It yields one of three outcomes, and the two failures are different errors because they call for opposite responses:

| Outcome | What it means | What a durable consumer does |
|---|---|---|
| An event | The envelope declares a supported version and the body matches that version's shape. | Hands it to the handler; acks on success. |
| Unsupported schema version | The envelope declares a version outside the supported set. The body is **not** examined: an older envelope whose body happens to parse against the current types is refused all the same. The error carries the version found, the versions supported, and the `event_id` as the envelope spelled it. | **Halts.** The message is left unacked, nothing after it is consumed, the halt is logged once at error level with the version found, the versions supported, the event id and the subject, and the consumer holds there until shutdown so the daemon stays up and `fq doctor` / `fq status` can report it as `halted`. Acking would erase readable history from every projection built from the stream; NAKing would retry a message this build can never parse. |
| Malformed | Not an event in any version: JSON that does not parse, a document with no `schema_version` anywhere, or a supported version whose body does not match its shape. | Logs, **counts**, and acks — the poison policy. Bytes that do not parse never will, and skipping them loses nothing readable. The count is reported beside the consumer by `fq doctor` and `fq status` as `malformed acked`, so "unparseable" and "a version this build cannot read" are two facts on the operator surface, never one. |

The version is looked for wherever a version has ever lived: inside `envelope` from v2 on, and at the top level for v1, whose flat shape predates the envelope. A v1 or v2 event on the stream therefore halts a v3 reader rather than reading as malformed, which is the difference between a replay that stops and says so and one that completes with a hole where that history was. A committed corpus under `services/fq-runtime/crates/fq-runtime/tests/corpus/events/` — every current event type as the serialisers write it, the v3 events an earlier build wrote in a shape the writers have since left (under `v3/superseded/`, each of which must read as the event its current file holds), plus hand-written v1 and v2 envelopes — is replayed through this boundary in CI, so a change to what the writers emit that the corpus does not record (by a version bump, or by a superseded file; see [When the version moves](#when-the-version-moves)), a reader that stops reading a shape the stream can still hold, or a reader that stops checking the version, fails on committed history rather than on a rebuild. `UPDATE_CORPUS=1` regenerates only the current files: when a change to what the writers emit leaves the old shape readable, the file as committed moves to `v3/superseded/` before the regeneration, and the superseded, v1 and v2 files are never regenerated.

There is no shim for an older version and none is planned while the runtime is pre-alpha: a build that halts on the stream's history is upgraded or rolled back, and the unacked message is where it resumes. Every consumer built on the shared durable loop halts, not only the projector — the version is a fact about the stream, and every reader of it is behind the same binary. A projection rebuild (the automatic one on a schema bump, or `fq projection rebuild`) replays through this same boundary, but not from the start of retention: it starts at the **replay floor** — the first stream sequence whose envelope declares a version in the supported set, found by binary search with this same probe — and keeps the projection's rows below it as they were ([#648](https://github.com/bricef/factor-q/issues/648); the mechanism is in [storage and scaling](storage-and-scaling.md#schema-versioning-a-bump-is-a-rebuild)). An unsupported version *after* the floor halts the replay as it halts any consumer.

### When the version moves

`schema_version` moves when this build's readers stop reading events already written at the current version: a shape is replaced, and the old one is dropped from the readers. It does not move for a change after which every event already on the stream still reads, whether that is a new event type, an optional field, a value added to a closed set, or a writer that emits a new shape while the readers go on accepting the old one. The test is the stream's own history read by the new build: if all of it still reads, the version stays.

A change that keeps the version can still be unreadable to a build from before it, which has never seen the new shape. Its changelog row says what such a build does with it. Adding `rejected` and `timeout` to `llm.failure`'s `error_kind` ([#546](https://github.com/bricef/factor-q/issues/546)) was a change of this kind: a build from before it cannot parse an `llm.failure` of either kind, and the version stayed at 3. The project is pre-alpha and does not support an older build reading a newer log, and it does not bump the version to make such a build halt instead. A bump would halt every durable consumer of that build on every event type, not only on the shape that changed.

A change that replaces what the writers emit keeps the old shape readable for as long as a stream can hold it: its retention window, 30 days by default. The corpus keeps an event in the old shape under `v3/superseded/` to hold the readers to that. The base64 `final_state_blob` of `invocation.archived` ([#981](https://github.com/bricef/factor-q/issues/981)) is the first v3 change of this kind. Every earlier v3 change added to what a writer could emit; this one replaces a shape the writers used.

The per-payload `schema_id` (`factor-q/<event_type>@1`) does not move with such a change either: no reader consults it, and the two shapes of the field are told apart by the value itself, so a new id would tell no reader anything; it moves when a reader has to choose between two versions of one payload by id rather than by shape.

## Annotations

Open key/value commentary about an event. `Map<string, JsonValue>` with a registry of well-known keys; unknown keys are permitted.

> **Written by the runtime today. Agents have no way to annotate, and the
> keys below are a reserved vocabulary rather than an available channel.**
>
> The layer is live and load-bearing — the dispatcher and the advisory
> watch record dead-letter metadata here, and the runner attaches the
> context-pressure warning — but every writer is host code. No built-in,
> tool or reducer intent lets an agent attach an annotation to its own
> event, and nothing in an agent's prompt or tool surface offers one.
>
> Read the well-known keys below as the shape the channel will take, not
> as something an agent can use now. Anything claiming to have "flagged
> this for review" via annotations is describing a capability that does
> not exist (#90).

### When the agent write path arrives

**Consumer-driven: the write path lands when something reads it.** The
readers this layer exists for — the annotation registry and the learning
loop — are still design, not code
(`docs/design/aspirational/inter-node-contracts-and-event-layers.md`).
Building the producer first would give agents somewhere to write that
nothing consumes, which is the same trap one layer down: annotations are
stripped at the consumer barrier by design, so no agent ever reads them
back.

The interface it should take is already decided, in
[ADR-0016](../../adrs/accepted/0016-typed-operations-no-free-form-apis.md):
typed operations such as `annotations.add_note(text)` and
`annotations.record_confidence(score)`, never a free-form
`annotations.set(key, value)`. That ADR is a point-in-time record and
describes the intended interface, not a shipped one.

Note that `reasoning` needs an answer before any write path opens: it is
chain-of-thought, annotations ride every event, and the log is retained —
so the retention and payload cost of an agent-written trace is a decision
in its own right, not a detail of the plumbing.

```json
{
  "notes": "tried two approaches before settling on this",
  "confidence": 0.7,
  "reasoning": "...chain-of-thought...",
  "sources_considered": [ "...citation array..." ],
  "flags": [ "needs_human_review" ]
}
```

The field is omitted entirely when empty.

### Well-known keys

The reserved vocabulary. Four of the five have **no writer at all** today;
`flags` is written by the runtime. The "Status" column says which is which,
so a reader can tell the shipped part from the reserved part.

| Key | Type | Status | Semantics |
|---|---|---|---|
| `notes` | string | Reserved — no writer | Free-form commentary from the producing agent. |
| `confidence` | number | Reserved — no writer | Self-reported confidence. Advisory only — calibrated confidence comes from a verifier node, not from the producer. |
| `reasoning` | string | Reserved — no writer; see the retention question above | An agent's **self-reported** working, in prose it chose to write. The fresh-context discipline depends on this never reaching a downstream agent's prompt. **Not** the model's actual reasoning: since [ADR-0034](../../adrs/accepted/0034-reasoning-as-a-content-part.md) that is a typed content part on the message (`llm.response` `parts`), in the payload layer. Two different things that share a name — this key is commentary, the part is the provider's own record of the turn. |
| `sources_considered` | array of `Citation` | Reserved — no writer | Sources looked at but not directly used in the payload. Sources actually used belong in a typed `Citation[]` field on the payload. |
| `flags` | array of strings | **Runtime writes this** | Markers the producer wants downstream humans (or a meta-agent) to see. |

The host also writes its own keys on dead-letter events:
`trigger_subject`, `trigger_payload`, `trigger_stream_seq`,
`trigger_stream_epoch`, `trigger_id`, `dead_letter_source`, and, from
the advisory watch, `advisory_id`, `unattributed`, `unattributed_kind`,
`start_unchecked` and `duplicate_check` (`fq-runtime`'s `dead_letter.rs`
defines each). Those are runtime bookkeeping rather than commentary,
and are deliberately not part of the reserved vocabulary above.

> **Known divergence:** the runtime's one `flags` writer — the
> context-pressure warning in `worker/reducer/runner/llm.rs` — emits an
> object (`{"context_pressure": "…"}`), not the array of strings this
> table specifies. `Annotations` is `Map<string, JsonValue>`, so nothing
> catches it. Recorded rather than silently resolved: which shape is right
> is a decision, and it is tracked on #90.

### The annotation barrier

The single rule that makes the three-layer model work: **the executor strips annotations from the input context when building the prompt for a consuming agent.** A consuming agent sees the payload and selected envelope fields, never the annotations from upstream events.

This is enforced by [`Event::for_consumer_context`](#consumer-view) in the runtime, not by convention.

**Reasoning is barred too, and it does not live in this layer.** Since [ADR-0034](../../adrs/accepted/0034-reasoning-as-a-content-part.md) a model's reasoning is a typed content part on the message, which puts it in the **payload** — the layer `for_consumer_context` deliberately does *not* strip. The barrier is therefore stated on the content rather than on the container: **a consuming agent sees no upstream reasoning, whether it arrives as an annotation or as a payload part.** Stripping annotations alone no longer discharges the rule.

**The boundary is the invocation, not the turn.** Replaying a model's own reasoning back to it within its own conversation is not a barrier violation — it is one agent, one context, and the reasoning is its own working, which is what every provider's contract assumes. The barrier governs what a *consuming* agent sees of a *producing* agent's work. ADR-0034 § D6 is the authority.

### Consumer view

`Event::for_consumer_context()` returns a `ConsumerView { envelope, payload }` whose `Serialize` impl produces `{"envelope": ..., "payload": ...}` with no `annotations` key — even when the underlying event has annotations. This is the only sanctioned way to feed an upstream event into a downstream agent's prompt context.

Direct access to `event.annotations` remains available for humans, meta-agents, and the learning loop. Only the consumer-prompt path is barred.

## Subject Hierarchy

Events are published to NATS subjects following this pattern:

```text
fq.agent.{agent_id}.{event_type}[.{sub_type}]
fq.worker.{worker_id}.{event_type}[.{sub_type}]
fq.system.{event_type}
```

Concrete subjects:

| Subject | Event |
|---|---|
| `fq.agent.{agent_id}.triggered` | An invocation has started |
| `fq.agent.{agent_id}.llm.request` | LLM call about to be made |
| `fq.agent.{agent_id}.llm.dispatched` | LLM call has returned to the runtime (WAL middle-state) |
| `fq.agent.{agent_id}.llm.response` | LLM call has returned and the response is durably written (carries `envelope.cost`) |
| `fq.agent.{agent_id}.llm.failure` | LLM call ended without a response — a provider error, or a 200 with nothing in it (carries `envelope.cost` only when the provider's usage was recoverable) |
| `fq.agent.{agent_id}.tool.call` | Agent is invoking a tool |
| `fq.agent.{agent_id}.tool.dispatched` | Tool has returned to the runtime (WAL middle-state) |
| `fq.agent.{agent_id}.tool.result` | Tool invocation has completed (success or failure) |
| `fq.agent.{agent_id}.invocation.ambiguous` | An invocation is in recovery limbo — an ambiguous WAL row on restart, or an automatic resume that could not be carried out — and needs operator attention |
| `fq.agent.{agent_id}.invocation.stuck` | An in-flight invocation has crossed no step boundary within the daemon's derived stuck threshold — emitted by the control-plane sweep, once per crossing (#37) |
| `fq.agent.{agent_id}.invocation.ending_held` | Worker → control-plane: a finished run whose own `completed` or `failed` the archive sweeper holds; folded as that ending ([#1071](https://github.com/bricef/factor-q/issues/1071)) |
| `fq.agent.{agent_id}.invocation.archived` | Worker → control-plane: invocation reached terminal; hand off the final state |
| `fq.agent.{agent_id}.invocation.operator_recovered` | Operator → control-plane: operator-issued terminal transition (`fq invocation drop`) |
| `fq.agent.{agent_id}.invocation.operator_resumed` | Operator → worker: interrupted-result injection (`fq invocation resume`), with completed call ids and optional reason |
| `fq.agent.{agent_id}.host_notice` | A durable host notice was injected into the conversation at a step boundary |
| `fq.agent.{agent_id}.invocation_summary` | One-line operator-facing summary; always published under the reserved `summary` agent id |
| `fq.agent.{agent_id}.completed` | Invocation has finished successfully |
| `fq.agent.{agent_id}.failed` | Invocation has terminated with an error |
| `fq.worker.{worker_id}.heartbeat` | Worker liveness signal (periodic) |
| `fq.worker.{worker_id}.orphaned` | Worker heartbeat lapsed without clean shutdown — emitted once per alive→stale transition by the coordination sweep (#64); payload carries `worker_id` and `last_heartbeat_ms` |
| `fq.worker.{worker_id}.invocation.archive_acked` | Control-plane → worker: archive row written; safe to delete local `invocation_state` |
| `fq.system.startup` | Runtime lifecycle — startup |
| `fq.system.shutdown` | Runtime lifecycle — shutdown |
| `fq.system.task_failed` | A hosted task inside `fqd` exited with an error |
| `fq.system.recovery` | Daemon-startup snapshot of in-flight invocation categorisation |
| `fq.system.mcp.log` | A log record forwarded from a connected MCP server (ADR-0020); daemon-scoped, so no agent or invocation |
| `fq.system.maintenance` | One maintenance task run, as it ended (#257) — success, failure, or the refusal of a task name this build does not know; daemon-scoped |
| `fq.system.operator_signal` | A component of the daemon says an operator should look at something ([#736](https://github.com/bricef/factor-q/issues/736)) — one subject for every source, because the pane selects on severity and source together and both live in the payload |

### Rationale

- **Agent ID in the subject, not just the payload.** A consumer can subscribe to `fq.agent.researcher.>` to only see events from the researcher agent without filtering in application code.
- **Hierarchical types** (`llm.request` vs `llm.response`). Allows wildcards: `fq.agent.*.llm.>` matches all LLM events across all agents.
- **System events are a separate namespace.** Runtime lifecycle is not tied to any agent.
- **`fq.maintenance.>` is not in this table, and that is the point.** It is the *inbound* half of maintenance — commands an external scheduler (fq-cron) publishes to ask the daemon to run a named housekeeping task — and commands are not facts, so they do not belong in the event log (ADR-0026). They ride their own JetStream stream (`fq-maintenance`, 24h, uncompressed), disjoint from both the event stream's subject set and `fq.trigger.>`; the daemon's maintenance consumer answers each one with a `maintenance_run` event on `fq.system.maintenance`, which *is* a fact and is in the table above.
- **Worker-scoped subjects (`fq.worker.>`)** for events whose audience is one specific worker rather than every consumer of the agent's lifecycle: heartbeats, and the control-plane → worker `invocation.archive_acked` reply. Worker-scoped subscriptions stay narrow with a single filter (`fq.worker.{worker_id}.>`) and avoid cross-worker delivery noise. The fan-out subjects (`fq.agent.>`) remain the canonical place for invocation lifecycle events the rest of the system should see. `worker.orphaned` also rides this namespace — not because its audience is the (dead) worker, but because it is worker- not agent-scoped; system-wide reactors subscribe with the `fq.worker.*.orphaned` wildcard.
- **WAL middle-state events** (`llm.dispatched`, `tool.dispatched`) sit between the request and result. They're an operational signal — recovery uses the SQLite WAL rows, not these events, but they let observers see "the call has returned, we're about to write the result."

## Event Types

### `triggered`

Published when an agent invocation begins. Carries a snapshot of the agent's configuration so the event log is self-contained for replay even if the agent definition is later modified.

```json
{
  "trigger_id": "01890000-0000-7000-8000-000000000001",
  "trigger_source": "manual | subject | schedule",
  "trigger_subject": "tasks.research.topic-x",
  "trigger_payload": { "...arbitrary input data..." },
  "config_snapshot": {
    "name": "researcher",
    "model": "claude-haiku",
    "system_prompt": "You are a research agent...",
    "tools": ["read", "web_search"],
    "sandbox": {
      "fs_read": ["/project/docs"],
      "fs_write": ["/project/output"],
      "network": ["*.api.internal"],
      "env": ["RESEARCH_API_KEY"],
      "exec_cwd": ["/project"]
    },
    "budget": 0.50,
    "sampling": { "...": "MCP capability grants, omitted when nothing is granted" },
    "sampling_validation": { "...": "redaction + evaluator gates, omitted when empty" }
  }
}
```

**Design notes:**

- **`config_snapshot` is a partial capture, and the gap matters.** The intent is that the trace shows exactly what was running even after the definition changes. `ConfigSnapshot` carries eleven of `Agent`'s sixteen fields; **`max_iterations`, `effort`, `trigger`, `mcp_servers` and `static_resources` are not captured**, and every one of them changes what actually ran. Two invocations of the same agent across an `fq reload` that altered any of them produce identical snapshots. Treat the snapshot as the configuration that shaped the *conversation*, not as the full definition — closing the gap is a code change, tracked as one.
- **`trigger_id` names the trigger this invocation came from.** UUIDv7, minted or honoured per the [trigger wire contract](trigger-wire-contract.md#trigger-identity-fq-trigger-id), where it travels as the `Fq-Trigger-Id` header. Before it existed, an invocation was linked to its trigger only by *content* — matching subject and payload — which cannot distinguish two identical triggers and cannot be keyed on. This is that link, by identity.
- **`trigger_id` is optional on read, always written.** Every `triggered` event published since 2026-08-10 carries one; events already on the log do not, and the field deserialises as absent for them. It is optional for exactly that reason and no other — a required field would fail replay of the existing log and refuse events from older peers (invariant 12).
- **`trigger_source` indicates who initiated.** `manual`, `subject`, or `schedule`.
- **`trigger_payload` is opaque.** Any JSON value, defined by the trigger source.

### `llm.request`

Published immediately before an LLM call is made.

```json
{
  "call_id": "0198f2a1-4c3b-7d21-9e88-5a0b1c2d3e4f",
  "model": "claude-haiku",
  "messages": [
    { "kind": "system", "text": "..." },
    { "kind": "user", "text": "..." },
    {
      "kind": "assistant",
      "parts": [
        { "kind": "reasoning", "model": "claude-haiku", "content": { "kind": "signed", "text": "...", "token": "..." } },
        { "kind": "text", "text": "..." },
        { "kind": "tool_call", "tool_call_id": "...", "tool_name": "read", "parameters": {} }
      ]
    },
    {
      "kind": "tool_results",
      "results": [
        { "tool_call_id": "...", "output": "...", "is_error": false }
      ]
    }
  ],
  "tools_available": [
    { "name": "read", "description": "...", "parameters_schema": {...} }
  ],
  "request_params": {
    "temperature": 0.7,
    "max_tokens": 4096
  },
  "origin": { "kind": "agent_turn" }
}
```

**Design notes:**

- **Full message history is sent every time.** Reconstructing context from earlier events would be fragile.
- **This is where the reasoning round-trip is observable.** An assistant turn's `reasoning` parts are replayed here on every subsequent call, which is the whole point of [ADR-0034](../../adrs/accepted/0034-reasoning-as-a-content-part.md): a provider that returns reasoning gets it back. **A cross-model edge strips them** — reasoning is tied to the model that produced it, so a request built for a different model carries none.
- **One `tool_results` message answers one assistant turn**, carrying every result rather than one message per result.
- **`tools_available` is a snapshot per call.** Tool schemas can change between calls.
- **`call_id` correlates with the response.** It is a UUID the runtime mints for the call, not a provider identifier — unlike `tool_call_id`, which comes from the provider and is carried through verbatim in whatever shape it arrives.
- **`origin` says what prompted the call.** `agent_turn` for a reducer-driven reasoning turn, or `sampling` / `elicitation` with the requesting MCP server's name (ADR-0018), so the request/response trace is self-describing about whose spend it is. Absent on events written before the field existed, which read as `agent_turn`.

### `llm.dispatched`

WAL middle-state event for LLM calls. Emitted between `llm.request` and `llm.response` once the request has returned control to the runtime, before the response is durably written.

```json
{
  "call_id": "0198f2a1-4c3b-7d21-9e88-5a0b1c2d3e4f",
  "model": "claude-haiku"
}
```

**Design notes:**

- **Operationally informational.** Downstream consumers can ignore it; recovery uses the `llm_dispatch.status = 'dispatched'` row in the worker store, not this event.
- **Same call_id as the matching `llm.request` / `llm.response`.**

### `llm.response`

Published when an LLM call returns and the response is durably written. The envelope carries cost metadata (`envelope.cost`) — there is no separate cost event.

```json
{
  "round": 3,
  "call_id": "0198f2a1-4c3b-7d21-9e88-5a0b1c2d3e4f",
  "parts": [
    {
      "kind": "reasoning",
      "model": "kimi-k2-instruct",
      "content": { "kind": "plain", "text": "The docs overview is the cheapest place to..." }
    },
    { "kind": "text", "text": "I will research the topic by first..." },
    {
      "kind": "tool_call",
      "tool_call_id": "tool-01HXJ...",
      "tool_name": "read",
      "parameters": { "path": "/project/docs/overview.md" }
    }
  ],
  "stop_reason": "tool_use | end_turn | max_tokens | stop_sequence",
  "usage": {
    "input_tokens": 1234,
    "output_tokens": 567,
    "reasoning_tokens": 402,
    "cache_read_tokens": 0,
    "cache_write_tokens": 20,
    "cache_write_5m_tokens": 5,
    "cache_write_1h_tokens": 15
  },
  "origin": { "kind": "agent_turn" }
}
```

**Design notes:**

- **`round` numbers agent turns.** An agent turn's response opens the next Round. A `sampling` or `elicitation` call runs inside a tool call, so its response carries that tool call's Round and does not advance the count — the tool's own result and the next agent turn keep the numbers they would have without it, and a resume numbers them the same way ([#824](https://github.com/bricef/factor-q/issues/824)).
- **Cost rides on the envelope.** See [Cost metadata](#cost-metadata) above. Consumers query `WHERE event_type IN ('llm_response', 'llm_failure') AND total_cost IS NOT NULL` for cost-bearing per-call events.
- **A lost one is published again, as itself.** The worker closes the call's WAL row with its cost, and keeps this event on it, envelope included (worker schema v14), before it publishes it, and lets the copy go once the publish returns. A run waits for each publish before it does anything else, so only its last call can still have a copy kept: a bus fault or a stop fell at that publish, or just after it. The next start publishes the kept `llm.response` before the run goes on, and the run's next events chain on from it ([#1168](https://github.com/bricef/factor-q/issues/1168)). An operator's drop of the run in the meantime publishes it before the drop, by the same code, and lets the copy go the same way ([#1169](https://github.com/bricef/factor-q/issues/1169); see [`invocation.operator_recovered`](#invocationoperator_recovered)). A drop that publishes nothing first, a live one whose run's step then fails to publish it, or one another daemon handled, leaves it to the archive sweeper of the daemon that holds the row, which publishes it the same way before it hands the finished row off ([#1199](https://github.com/bricef/factor-q/issues/1199)). A build that cannot read the kept copy (an envelope version it does not read) publishes nothing for it and logs the loss at error, with the cost the call's row records. A drain or a halt stops a run after the copy is let go, so nothing is published again after one. When the first copy had reached the stream, the second is the same event, with the same `event_id` and `timestamp`, which the broker drops inside the stream's 120 s duplicate window and the projection keeps one row for past it, so the call's cost is counted once. A reader of the raw stream meets two copies only when the stop fell between the broker storing the event and the worker letting its copy go, and the restart came more than 120 s later; keyed on `event_id`, they are one.
- **One too large for the broker goes out without its parts** ([#1017](https://github.com/bricef/factor-q/issues/1017)). When the broker refuses the whole event for its size, the worker publishes in its place the very event less its parts: the same envelope, `event_id`, timestamp, parent and `cost` included, the same annotations, `round`, `stop_reason`, `usage` and `origin`, `parts` empty, and `parts_withheld` saying how large the whole event was on the wire, its JSON and the header sent with it, and the broker's limit: `"parts_withheld": {"size_bytes": 1153433, "limit_bytes": 1048576}`. The run then ends on a `payload_too_large` [`failed`](#failed), which chains on from it. So the call's usage and cost are on the stream, and every cost report counts the call, while nothing of the answer is: an empty `parts` beside `parts_withheld` says nothing of what the model said, and `fq invocation turns` shows the turn as an error giving that reason. `parts_withheld` is absent on every response that went out whole. Before it goes out, the call's WAL row keeps it in the whole event's place, and keeps it after (the answer stays in the row's `response`). So a stop before the run's end leaves it for the next start, which publishes the same event again, with the same `event_id`, and ends the run on the refusal it records, whatever limit the broker has come back with: a resume never goes on with an answer the stream says it does not hold. The copies count once, as above. A broker that refuses even the event without its parts still sees the run end, on the whole event's refusal, with the call's cost in the `failed` alone. Under a broker whose limit was lowered after the whole event went out, the next start measures the kept whole event, finds it too large, and publishes it without its parts under the same `event_id`, so the projection keeps one row for the two.
- **`tool_call_id` is assigned by the LLM.**
- **`usage` carries raw token counts**, mirrored in `envelope.cost` along with the computed dollar values.
- **Cache-write TTL fields are an optional decomposition.** `cache_write_5m_tokens` and `cache_write_1h_tokens` are present only when the provider reports the split; both are subsets of `cache_write_tokens`. An absent split leaves the historical five-minute pricing rule in place.
- **`parts` is an ordered list, and a response is an assistant turn** — so it carries assistant parts only (`text`, `reasoning`, `tool_call`) and structurally cannot contain a tool result. This replaced the flat `content` + `tool_calls` pair in v3; see [ADR-0034](../../adrs/accepted/0034-reasoning-as-a-content-part.md).
- **Provider order is preserved; no canonical order is promised.** Anthropic requires thinking blocks first in an assistant turn, OpenAI-compatible providers carry reasoning as a sibling field where position is meaningless. The list is ordered as the provider returned it, and each adapter re-emits in whatever order its own API requires.
- **A `reasoning` part names the model that produced it.** Reasoning is model-tied: replaying it to a different model is at best wasted input tokens and at worst a protocol violation, so the strip on a cross-model edge keys on this field.
- **`reasoning.kind` is one of `plain` / `signed` / `opaque`.** `plain` carries readable working only (Kimi, DeepSeek); `signed` carries readable working plus a continuity token that must be echoed verbatim (Anthropic `thinking` — note the token *encrypts the full reasoning*, so the visible text is not the payload); `opaque` carries a token and no readable text at all. The token is either a provider block replayed whole (Anthropic `redacted_thinking`, `{"type": "redacted_thinking", "data": …}`) or a bare continuity token the runtime wraps as `{"type": "thought_signature", "signature": …}` (Gemini's `thoughtSignature`, since #600) — the `type` tells a reader which, and the adapter which way to replay it. **An `opaque` part is not an empty one** — omitting it, or recording it as an absent reasoning part, misstates what the turn contained.
- **`reasoning_tokens` is a decomposition of `output_tokens`, not an addition to it.** Providers already fold reasoning into the completion count, so `total_cost` is unchanged by its presence. It exists because for reasoning-first models the thought-vs-spoken split is most of the bill and was previously invisible. Absent when the provider reported no split, `0` when it reported one that was zero — see [Cost metadata](#cost-metadata).

### `llm.failure`

The other terminal outcome of an LLM call (#447): the provider errored, or returned a 200 with no content and no tool calls. Sibling of `llm.response` rather than a nullable-fields variant of it, so a consumer's match site says which case it is in.

```json
{
  "round": 4,
  "call_id": "0198f2a1-4c3b-7d21-9e88-5a0b1c2d3e4f",
  "model": "claude-haiku-4-5",
  "error_kind": "auth | rate_limited | invalid_response | rejected | request_failed | timeout | unpriced_model | empty_response",
  "error_message": "rate limited",
  "duration_ms": 4200,
  "usage": {
    "input_tokens": 1234,
    "output_tokens": 0,
    "cache_read_tokens": 0,
    "cache_write_tokens": 0
  }
}
```

**Design notes:**

- **`usage` is optional, and `None` is not zero.** Absent means "we do not know what the provider billed" — a transport failure yields no parsed body. Present means the counts are real: an empty completion still bills for the prefill. `envelope.cost` follows the same rule and is *absent*, never zeroed, when usage is unknown.
- **`error_kind` mirrors `LlmError`**, plus `empty_response`, which has no error counterpart and is the one failure kind that can bill. The kinds partition by what the provider said: `rate_limited` is a 429 (its `Retry-After`, when sent, is honoured below `LlmClient::chat` and named in `error_message`); `rejected` is any other 4xx the provider answered with, auth aside — the request itself was refused, and is not retried; `request_failed` is a 5xx or a transport failure; `timeout` is the runtime's own deadline on the call, `[worker] llm_timeout_secs`. Before [#546](https://github.com/bricef/factor-q/issues/546) every one of these arrived as `request_failed` with the status buried in `error_message`.
- **A failed call is not a failed invocation.** The agent-turn case publishes `failed` separately; a failed sampling or elicitation call declines the server's request and the invocation continues (ADR-0018).
- **`round` follows the `llm.response` rule.** A failed agent turn consumes a Round, because a Round is a model turn that happened, not one that succeeded; a failed sampling or elicitation call carries the Round of the tool call it ran inside.
- **A lost one is published again, as itself.** The worker closes the call's WAL row, and keeps this event on it, envelope included (worker schema v13), before it publishes `llm.dispatched` and `llm.failure`. When the daemon stops before a failed agent turn's run has ended, the next start publishes the kept `llm.failure`, then the run's `failed` ([#1108](https://github.com/bricef/factor-q/issues/1108)). A failed sampling or elicitation call's run goes on, so its row lets the copy go once the publish returns; when that publish fails, or the daemon stops at it, the tool call the call ran in is left in flight too, and the resume after an operator's `fq invocation resume` publishes the kept `llm.failure` before the run goes on, and the run's next events chain on from it ([#1167](https://github.com/bricef/factor-q/issues/1167)). An operator's drop of the run in the meantime publishes either before the drop, by the same code ([#1169](https://github.com/bricef/factor-q/issues/1169)): a sampling or elicitation call's while its row still keeps it, as the resume does, and a failed agent turn's found by the resume's rule, an agent turn's row closed failed with no deferral stamped on it, wherever it sits among the run's rows, whose wall-clock order a step of the clock can turn round. It does not publish the `rate_limited` one a deferral was decided on, which went out before the deferral was stamped. A drop that publishes nothing first, a live one whose run's step then fails to publish its `llm.failure`, or one another daemon handled, leaves either to the archive sweeper of the daemon that holds the row, which publishes it by the same code before it hands the finished row off, and asks only before the row's first archive, so an agent turn's, which its row keeps for good, goes out once ([#1199](https://github.com/bricef/factor-q/issues/1199)). None of these can tell whether the first copy went out, so each publishes it either way: a copy that did is the same event, with the same `event_id` and `timestamp`, which the broker drops inside the stream's 120 s duplicate window and the projection keeps one row for past it, so the call's cost is counted once. A reader of the raw stream past the window can meet two copies; keyed on `event_id`, they are one.
- **`duration_ms` includes the hidden retry attempts** inside `RetryingLlmClient`, which is the tell for a rate limit that eventually gave up. The attempt count itself is not surfaced — it lives below `LlmClient::chat` and belongs with #278.

### `tool.call`

Published when the agent invokes a tool. Each tool call in a single LLM response produces its own `tool.call` event.

```json
{
  "round": 3,
  "tool_call_id": "tool-01HXJ...",
  "tool_name": "read",
  "parameters": { "path": "/project/docs/overview.md" }
}
```

**Design notes:**

- **`round` is the initiating assistant turn's Round**, so every call and result from one model response shares a number and a reader can group them without walking the chain. It reads `0` on events written before the field existed, which is not a real Round.

### `tool.dispatched`

WAL middle-state event for tool calls, mirroring `llm.dispatched`. Emitted between `tool.call` and `tool.result`.

```json
{
  "tool_call_id": "tool-01HXJ...",
  "tool_name": "read"
}
```

### `tool.result`

Published when a tool invocation completes. Sandbox violations and other tool errors surface here with `is_error: true`, not as separate events.

```json
{
  "round": 3,
  "tool_name": "read",
  "tool_call_id": "tool-01HXJ...",
  "output": "# Overview\n\nThis project...",
  "is_error": false,
  "duration_ms": 12
}
```

Error case:

```json
{
  "round": 3,
  "tool_name": "read",
  "tool_call_id": "tool-01HXJ...",
  "output": "Path /etc/passwd is outside the agent's allowed filesystem scope",
  "is_error": true,
  "error_kind": "sandbox_violation",
  "duration_ms": 1
}
```

`error_kind` values: `sandbox_violation`, `invalid_parameters`, `execution_failed`, `timeout`, `permission_denied`. The two denials are easy to confuse and are not interchangeable: `sandbox_violation` is a granted tool refusing its target — a path outside the agent's filesystem scope, an `exec` `cwd` outside `exec_cwd` — and `permission_denied` is a call to a tool the agent was never granted, refused before anything runs. `timeout` is the host's own deadline on the call — `[tools] default_timeout_secs`, or the tool's own request clamped to `[tools] max_timeout_secs` ([#547](https://github.com/bricef/factor-q/issues/547)). It was previously unreachable: only `exec` had a deadline and it reports its own timeout as an ordinary `is_error` result, so nothing produced the kind. A run of `max_consecutive_timeouts` of them fails the invocation with `tool_error`.

**Design notes:**

- **`tool_name` is restated here**, even though the initiating `tool.call` already carries it, so a result renders on its own. The parameters are not restated — those stay on the call, reachable via `parent_event_id`. Empty on events written before the field existed.
- **`output` is capped** at `[tools] max_result_bytes` (262144 bytes by default), the truncation note included, for every tool and for error messages too. The cap counts the bytes the string takes in this event as JSON writes it, quotes excluded, so text full of control characters, quotes or backslashes is cut shorter than ordinary text; the note's counts are bytes of text. The cap is applied once, before the WAL write, so this field, the worker's WAL row and the tool message in every later `llm.request` carry the same text. A capped `output` keeps its start, cut on a character boundary, and ends with `(truncated at the 256.0 KiB tool-result cap: kept the first N of M bytes; the rest was dropped)` ([#827](https://github.com/bricef/factor-q/issues/827)).

### `host_notice`

Published by the runner when a queued host notice is drained into the conversation at a step boundary (#155, phase 1 of #88). It exists so an operator can see that the host spoke to the agent without diffing message arrays.

```json
{
  "kind": "context_pressure",
  "body": "<host-notice>context nearly full — wrap up or summarise.</host-notice>"
}
```

**Design notes:**

- **The WAL row is the source of truth, not this event.** `queue_host_notice` persists the notice into `worker.db`'s `host_notice` table before the `StepInput` that carries it is built, and resume replays that row verbatim. A notice recorded by an incarnation that then crashed is *not* re-emitted on resume — the event is observability, the row is the channel.
- **`body` arrives fully rendered**, `<host-notice>` sentinel included. Producers render once; replay never re-renders, so the exact string is what the model saw.
- **Production kinds:** `context_pressure` warns the agent when its model context crosses the soft threshold. `resume` tells an agent that an interrupted invocation restarted after a meaningful gap, including a coarse elapsed duration so it can re-verify volatile state; `tools_changed` lists tools added or removed while an invocation was suspended. The simulation harness also exercises the channel directly.

### `invocation.ambiguous`

Published by the worker on startup for an invocation in recovery limbo (#64), in either of two modes:

1. **Ambiguous WAL categorisation** — a `dispatched`-without-`completed` row. See `docs/design/committed/data-architecture.md` §3.4.
2. **Automatic resume not carried out** — a safe-resume/safe-replay invocation whose resume could not be carried out and left the invocation in flight (or its row unreadable). A resume that returns an error after the run reached its terminal event is not one: the worker row, not the error, decides ([#1005](https://github.com/bricef/factor-q/issues/1005)). `stuck_entity` is the sentinel `"recovery"`, `stuck_call_id` carries the invocation id, and `note` carries the resume error.

```json
{
  "stuck_entity": "tool_dispatch | llm_dispatch | recovery",
  "stuck_call_id": "tool-01HXJ...",
  "note": "Tool returned but no completion record"
}
```

**Design notes:**

- **Operator-triage event.** The control-plane consumes it and marks the ownership row `ambiguous`, which is what `fq invocation list --status=ambiguous` surfaces. It never moves a row that records the run finished: one that reads `completed` or `failed`, an operator's drop included, is left as it was, because the event can arrive after the run's ending (when the next start's wait for the coordination backlog runs out, its recovery reports a run killed mid tool call whose drop the last process had published but not yet folded), and the daemon logs the refusal at warn. A redelivery of the same event leaves an `ambiguous` row as the first delivery wrote it. `fq invocation drop` is the way out of both modes; `fq invocation resume` only of the first, since it reconciles a stuck dispatch and the second has none. The github-watcher treats it as a failed, operator-attention outcome.
- **Full context lives in the worker's WAL**, not on the wire. This payload is the minimum needed for an operator to find the row.
- **Once per invocation, across restarts.** Emission is guarded by the worker store's `ambiguous_reported_at` stamp, so a persistently-broken invocation does not re-fire on every daemon restart. In the second mode that also means the ownership row reads `ambiguous` only until the next start: that start's recovery restores it to `in_flight` before resuming the invocation again, and the stamp stops the event that would turn it back ([#1025](https://github.com/bricef/factor-q/issues/1025)).

### `invocation.stuck`

Published by the control plane's periodic sweep for an in-flight invocation that has stopped making progress: no step boundary within the daemon's stuck threshold, and no tool or model call open recently enough to explain the silence ([#37](https://github.com/bricef/factor-q/issues/37)).

```json
{
  "last_step_at_ms": 1767323065000,
  "stuck_after_ms": 4210000,
  "phase": "awaiting_model",
  "step_index": 7
}
```

**Design notes:**

- **The threshold is derived, not chosen.** `stuck_after_ms` is `2 × (timeout_max_attempts × llm_timeout_secs + tools.max_timeout_secs + 5s backstop grace)` — twice the longest a single reducer step can legitimately take, given the deadlines every call already runs under. At the shipped defaults that is 4,210 s. It rides the payload because a reader cannot recompute it: two daemons configured differently disagree about the same silent invocation, and both are right. `fq doctor` and `control.status` report the same number.
- **Once per crossing, never once per tick.** The sweep remembers the step boundary it flagged each invocation at. A row still stuck at that same boundary is the same finding and is not re-sent; a row that advanced and stalled again has crossed a second time and is. The event's arrival rate is therefore the rate of *new* stalls.
- **A report, not an intervention.** Nothing kills, re-dispatches or re-owns the invocation. The safety net under the call deadlines is meant to make a wedge visible, and an automatic remedy without a real stuck example to reason from would be a guess with the power to destroy work.
- **Distinct from `invocation.ambiguous`**, which is a restart-time verdict about a WAL that cannot be replayed safely. This one is about a runtime that is still running.
- **Not guaranteed once per invocation across restarts.** The crossing memory is in-process; a daemon restart re-reports any invocation still stuck. The WAL row is the source of truth for the condition, not the event.

### `invocation.deferred`

Published by the worker when it puts an in-flight invocation down rather than fail it ([#278](https://github.com/bricef/factor-q/issues/278)): the model is rate-limited past what the retry layer waits in place — the provider's `Retry-After` exceeded `[worker.llm_retry] max_retry_after_ms`, or the attempts ran out on a short one. Design: [provider throttle and deferral](provider-throttle-and-deferral.md).

```json
{
  "reason": "rate_limited",
  "model": "moonshotai/kimi-k3",
  "retry_after_ms": 300000
}
```

**Design notes:**

- **A decision, not a failure.** The `llm.failure` immediately before it (`error_kind: rate_limited`) is the cause; this event is what the runtime decided to do about it. No `failed` follows, the invocation's WAL row stays in flight with `phase = "deferred"` and the call's `llm_dispatch` row stamped `deferred_at` (what a resume classifies by), the workspace is kept, and the trigger — acked at the first WAL write, before any model call could be made — is neither NAK'd nor redelivered. Nothing that counts retries, in the runtime or in a trigger source such as the github watcher, sees anything.
- **`retry_after_ms` is the runtime's wait, not the provider's.** It is the largest of what the provider asked for, the model's escalating default pause (`[worker.throttle] default_pause_ms`, doubling per consecutive 429 wave) and whatever pause is still in force, so an invocation that keeps meeting a two-second `Retry-After` backs off anyway. The provider's own number is on the preceding `llm.failure`'s message.
- **The resume is not an event.** The invocation continues through the same recovery path a drain or a crash is followed by: after the dispatcher's timer, or at the next daemon start if the process stopped first. Its next `llm.request` starts a fresh chain. A resume that meets another rate limit emits another `invocation.deferred`.
- **One `reason` today.** The field is an enum so a reader switches on it; a future cause (a provider outage classified as such, say) is a new value, not a new event type.

### `completed`

Published when an invocation finishes without a runtime failure. Note
that "the runtime finished cleanly" and "the task was achieved" are
different axes — the latter is `task_status`.

```json
{
  "task_status": "success",
  "result_summary": "Completed research task and wrote findings to /project/output/report.md",
  "total_llm_calls": 4,
  "total_tool_calls": 7,
  "total_cost": 0.004523,
  "total_duration_ms": 12345
}
```

**`total_llm_calls`** counts the agent turns that returned a response —
not failed calls, and not `sampling` or `elicitation` calls, which run
inside a tool call rather than as turns of their own. **`total_cost`**
is every call's spend, server-initiated calls included. A resumed
invocation rebuilds both from its WAL by the same rule
([#824](https://github.com/bricef/factor-q/issues/824)).

**`task_status`** (#125): the agent's own declaration of how the *task*
went — `success | failed | blocked | partial`, defaulting to `success`
when absent (pre-#125 historical events; current runs cannot complete
without declaring — an undeclared run ends as a `failed` event via
budget/iteration exhaustion, not as `completed`). Orthogonal
to the runtime axis: `failed` events with a `FailureKind` model runtime
failure; `task_status` models "the runtime worked — was the goal
achieved?". Declared via the terminal `report_outcome` tool, which the
reducer harness intercepts as the terminal transition (never
dispatched) — the only completion path; a turn ending with no tool
calls is answered with a corrective host notice and another model
turn, never an implicit `success`.

**The run's ownership row follows it.** When the control plane's
coordination consumer folds a `completed`, it moves the run's
`coordination_invocation_owner` row to `completed`, writing the row if
the run has none, with the row's `archive_state` `pending` until
`invocation.archived` arrives. A run whose archive is late, refused or
held therefore reads as finished
([#1024](https://github.com/bricef/factor-q/issues/1024)), and so does
one whose own `completed` the archive sweeper holds, from the
[`invocation.ending_held`](#invocationending_held) it publishes instead
([#1071](https://github.com/bricef/factor-q/issues/1071)). The row
records the run as the one that ended it, at this event's own time, or
for a held ending at the time the run ended (`ended_by`, `ended_at`),
and a `completed` replaces an operator's drop whose archive has not
landed: the run reached its own ending
([#1070](https://github.com/bricef/factor-q/issues/1070)). A row that already records another ending keeps it: the
second ending is logged at error, or at warn only when the row records
`failed`, archived, with no ender on record, as a drop from before the
termination record left it. The same holds for a `failed` not in
`setup`. The whole lifecycle of the row is one transition table, in
`control_plane/ownership.rs`.

### `failed`

Published when an invocation terminates with an error.

Projection `error_kind` values use this same snake_case wire vocabulary. Rebuild the projection from NATS to normalize rows written by older versions that used concatenated names.

```json
{
  "error_kind": "budget_exceeded | llm_error | max_iterations | tool_error | sandbox_violation | runtime_error | trigger_exhausted | payload_too_large",
  "error_message": "Agent budget of $0.50 exceeded after 5 LLM calls",
  "phase": "llm_request | llm_response | tool_call | tool_result | setup | reducer | host_step_budget | budget",
  "partial_totals": {
    "total_llm_calls": 5,
    "total_tool_calls": 3,
    "total_cost": 0.512,
    "total_duration_ms": 8234
  }
}
```

**`phase: setup` means the run never made its first write to the worker's WAL** ([#1024](https://github.com/bricef/factor-q/issues/1024)). Every other `failed` is published for a run that made its first WAL write, whose row the run itself has just finished, storing that `failed`. It carries the phase of what the run was doing. A run that did make its first write, and whose row an operator's drop then finished, or finished and handed off, publishes no `failed` of its own (see [`invocation.operator_recovered`](#invocationoperator_recovered)). A run fails before its first WAL write when it is refused for an unavailable MCP server, when its `triggered` is too large for the broker, or a host notice queued for it before its first step is (only tests queue one that early today), and when the reducer's first step errors; a dead letter's `failed` names a run that never existed. Readers rely on it: a run with no start on record is one whose trigger may still be run by a later copy, and a `failed` in any other phase for such a run would read as a start that never happened.

**A started run's `failed` is stored before it is published** ([#1070](https://github.com/bricef/factor-q/issues/1070)). A run that made its first WAL write ends on a `failed` as it ends on a `completed`: the write that marks its row finished stores the event, and the event is published after it, so a publish lost after the mark is the archive sweeper's to repeat, the same event. The write lands only on a row still in flight, the same condition an operator's drop marks the row on, so one of the two wins. Builds before this published a mid-step `failed` first and marked the row after.

The runtime reads the WAL row as it publishes a `failed` with no row of its own to store it in, in the one function every such `failed` goes through. When the row is gone it tells a run that never wrote one from a run whose row was handed off by what the run's own drive did: whether its first write landed in this drive, or the drive resumed from a row. That function takes only a `failed`, so a new failure path gets the rule by going through it. Nothing forces a new path to: what catches one that does not is a check in the runtime's test build, on every event a run publishes, that fails any test driving a run to a `failed` in another phase with no WAL row. A path no test drives is not checked.

The rule holds for events published by this build and later. An earlier build's `failed` can be in another phase for a run that had no WAL row (the changelog entry below lists which), so a reader of older events, or one replaying the stream from its start, can meet one.

The control plane's coordination consumer moves the run's ownership row to `failed`, with its archive pending, when it folds a `failed` outside `setup`, as it does for a `completed`, and writes no row for one in `setup`: a row is what startup recovery, the dispatcher and the dead-letter watch read as a start. A consumer that replays the stream from its start, a recreated durable say, meets the `failed` events of earlier builds too, and some of those are in another phase for a run that never started; it writes a `failed` row, its archive pending, for each such run, which no archive ever follows and which reads as a start on record.

**`payload_too_large`** ([#828](https://github.com/bricef/factor-q/issues/828)): an event of the run was larger than the broker's `max_payload`, so the bus refused it and the run ended there. The event is never truncated, since the record would then say something other than what the model saw. The run ends with one `failed` of this kind, carrying the detail below; its `phase` is that of the refused event (`reducer` for the run's own terminal event), or `setup` when the run had not yet made its first WAL write (`triggered`, or a host notice queued before the first step). Where the refusal lands decides the rest:

- **`triggered`**, before anything durable exists: the `failed` is the whole record, with no `triggered` before it, so it names the trigger itself in the annotations `trigger_id` and `trigger_subject`, the keys a dead letter uses (it is not one: those are read as a dead letter only on a `trigger_exhausted` failure). The dispatcher consumes the trigger rather than redelivering it, since every attempt would build the same event. The github-watcher binds a run to its issue through `triggered`, so it never sees this failure.
- **A host notice queued before the first step**, also before anything durable exists (only tests queue one that early today): the `triggered` is already on the stream and names the trigger, so the `failed`, in `setup`, follows it with no annotations, and the dispatcher consumes the trigger as above.
- **Any event during the run**, live or rebuilt by a resume's replay: the worker's row is marked terminal with the `failed` stored in it, and the `failed` is published, so the workspace is reclaimed and the next start has nothing to resume; `invocation.archived` follows. When the event refused is an `llm.response`, the one event carrying its call's usage and cost, it has first gone out without its parts, and the `failed` chains on from it ([#1017](https://github.com/bricef/factor-q/issues/1017); see [`llm.response`](#llmresponse)). When the run ends on a resume, the resume returns an error, and startup recovery reads the worker row, finds the run ended, logs that at warn and publishes no `invocation.ambiguous` ([#1005](https://github.com/bricef/factor-q/issues/1005)).
- **`completed`**, or a `failed` the reducer decided: measured before the row goes terminal, and replaced by this `failed`, which is stored and published in its place.
- **`invocation.archived`**, after the outcome is out: not a failure of the invocation, and no second terminal event follows.

The archive is where this does not end cleanly. `invocation.archived` carries the run's state as base64, four bytes for every three (see [`invocation.archived`](#invocationarchived)). A run that ends at an `llm.request` holds that request's messages in its state, so its archive is over the limit too, unless what the request carries besides its messages, its tool definitions mostly, is more than a quarter of the limit. A run that ends at a `tool.result` or at its own terminal event does not hold the refused event in its state, so its archive is refused only if the conversation before it was already that large, and one that ends at `triggered` has no row to archive. The archive sweeper holds a row whose archive is refused: it publishes nothing more for it, keeps it whole, says so once per daemon run, offers it again at the next start, and goes on to the rows behind it, and `fq doctor` and `fq status` list the hold with its reason and remedy under `archive_sweep` (see [When the archive sweeper holds a terminal row](../../guide/operating-the-daemon.md#when-the-archive-sweeper-holds-a-terminal-row)). The control plane's ownership row reads the run's `failed` from the moment it is folded, with its archive pending for as long as the sweeper holds the row, and `fq invocation list` and `show` say `held` while it does ([#1024](https://github.com/bricef/factor-q/issues/1024)).

It is not `runtime_error` for the reasons `max_iterations` and `trigger_exhausted` are not: a configured limit doing its job is not a defect, and a reader that retries by kind has to tell it apart, because the same work is likely to build the same event. The github-watcher treats it as final.

With a detail ([#952](https://github.com/bricef/factor-q/issues/952)):

```json
{
  "error_kind": "payload_too_large",
  "error_message": "event of 1153433 bytes exceeds the broker max_payload of 1048576 bytes",
  "phase": "llm_request",
  "partial_totals": { "total_llm_calls": 2, "total_tool_calls": 1, "total_cost": 0.000216, "total_duration_ms": 4200 },
  "detail": {
    "kind": "payload_too_large",
    "event_type": "llm_request",
    "size_bytes": 1153433,
    "limit_bytes": 1048576
  }
}
```

`detail` is optional and absent from the wire when a failure has none. Only a `payload_too_large` failure carries one today. It is one of these, tagged by `kind`:

| `kind` | Fields | Meaning |
|---|---|---|
| `payload_too_large` | `event_type`, `size_bytes`, `limit_bytes` | An event was too large for the broker to accept. `event_type` is that event's own `event_type`, the real name (`llm_request`, `tool_result`, …); a reader built on `fq-ops` that lacks the type holds it as `EventKind::Unknown`, and writes `unknown` only if it re-serialises the event. `size_bytes` is the event's size on the wire, its JSON and the `Nats-Msg-Id` header sent with it, which is what the broker measures, and `limit_bytes` the broker's `max_payload`, both in bytes. |
| `unknown` | none | Never written by the runtime. It is what a reader built on `fq-ops` holds for a detail whose `kind` it does not know — one a newer build added — with that kind's fields discarded on the way in. Re-serialised, it writes `{"kind": "unknown"}`. |

**Design notes:**

- **Typed, not a map.** Each kind of detail is a declared shape, pinned by the compiler and by the golden corpus like every other payload; a map of free keys would bypass both, and its names would drift. The cost accepted is that a new kind is a code change and a corpus exemplar. `error_message` keeps the same facts in prose, for people.
- **Orthogonal to `error_kind`.** The kind is the bucket a failure is counted in; the detail is what was measured when it happened.
- **Older readers.** No reader of the schema refuses a key it does not know, so one built before `detail` existed ignores it, and adding the field needed no version bump. A reader built on `fq-ops` that does not know a detail's `kind` reads it as `unknown` and keeps the rest of the event — kind, phase, message, totals — since an optional enrichment must not cost it the record of why a run ended. Only an unknown `kind` degrades: a known kind with a malformed body fails the event, as a malformed known payload does. The Go github-watcher and `fq-metrics` decode named fields and never read `detail`.
- **An older reader cannot read a `payload_too_large` failure at all.** `error_kind` has no fallback value, unlike `detail`, so a reader built on `fq-ops` before [#828](https://github.com/bricef/factor-q/issues/828) fails to parse the whole `failed` event: its durable consumers ack it as malformed, so its projection never records that run's terminal row, and the readers that parse the tail (`turn.list`, the dead-letter list) fail on it. The version does not move for that (see [When the version moves](#when-the-version-moves)); a fallback for kinds added after this one is [#1012](https://github.com/bricef/factor-q/issues/1012). The Go github-watcher and `fq-metrics` read `error_kind` as a string and are not affected.

### `invocation.ending_held`

Published by the worker's archive sweeper for a finished run whose own ending it holds ([#1071](https://github.com/bricef/factor-q/issues/1071)). A run's ending reaches the control plane as its `completed` or `failed`; when the run's finishing write landed and that publish was lost, the sweeper republishes the event the run stored with its WAL row. Two holds keep that stored ending off the stream: this build refuses to republish it (`stored_event_refused`: an envelope version it does not read, or not this run's ending), or the broker refuses it for its size (`payload_too_large`, as when `max_payload` was lowered after the run stored it). This event says instead that the run ended and how, so the ownership row does not read `in_flight`, or stay absent, while the worker's row is finished.

```json
{
  "outcome": "completed | failed",
  "ended_at_ms": 1716640135789,
  "started_at_ms": 1716640123456,
  "worker_id": "worker-001",
  "reason": "stored_event_refused | payload_too_large",
  "totals": {
    "total_llm_calls": 2,
    "total_tool_calls": 1,
    "total_cost": 0.125
  }
}
```

**Design notes:**

- **Nothing is copied from the stored event**, so the shape is fixed and small: ids the bus already accepts, two enums, numbers. Its size is a few hundred bytes plus the agent and worker ids, whatever the stored event's size (a test pins the bound), far under any `max_payload` a broker runs with. If a broker refuses even this for its size, the sweeper logs that at error and does not try again that daemon run.
- **`outcome`** is read from the worker row's phase, which the run's finishing write set together with the stored event, by the rule `invocation.archived`'s `final_phase` is read by: `failed` is a failure, anything else a completion. So the archive that follows an operator's release never contradicts it. A run that made its first WAL write never fails in `setup`, so a held ending is always one of the two endings.
- **`ended_at_ms` is when the run ended**, the row's `terminal_at`, and `started_at_ms` its `started_at`. The envelope's `timestamp` is when this copy was published, which can be days later; a reader that records when a run ended takes `ended_at_ms` ([#1070](https://github.com/bricef/factor-q/issues/1070)). A row the fold writes is dated at `started_at_ms`, so `fq invocation list` shows the run's start, not the fold's time.
- **`worker_id`** is the worker holding the row, and the owner of a row the fold writes, where the run's own ending names the agent until the archive arrives. A daemon's worker id is new each daemon run, so copies published by two runs name two workers.
- **`reason`** is an enum, and a value a newer build adds reads as `unknown`.
- **`totals`** are the run's totals as the worker's per-call rows give them, recomputed by the rule a resume rebuilds them by, not copied from the stored ending: `total_llm_calls`, the agent turns that produced an outcome; `total_tool_calls`, the tool calls that completed; `total_cost`, the cost of every completed model call, sampling and elicitation included. A test runs the real runner over seeded scripts and pins that these equal the totals the run's own ending carries, field by field and to the bit. They are **left out** when the run's stored ending is readable and carries other figures, because that ending could still reach the stream under a raised limit, and the stream would then carry two figures for one run. The comparison is exact: a figure reads back as it was written ([#1099](https://github.com/bricef/factor-q/issues/1099)), so equal figures are the same text on the wire. A stored ending this build cannot read cannot be compared, so its recomputed totals go out uncompared; that stored ending never reaches the stream, since no later build reads an older version and the operator's release discards it. The **duration is never carried**: the one a run's ending carries is its last attempt's, which the rows do not hold.
- **No cost report counts it.** Each model call's usage and cost went out on its own `llm.response` or `llm.failure` when it was made, and the cost queries sum only those (and the summariser's `invocation_summary`). The projection gives this event no cost and no duration column, so it cannot be summed even by a query that forgot the allowlist. `totals` is the run-level copy, as a `completed`'s are.
- **Once per daemon run.** It goes out on the sweeper's pass that holds the row, and counts as sent only once the broker has it, so a bus error sends it on the next pass. A row held for size sits the rest of the run out, but its held ending is still sent. It goes out again after a restart, when the new run's sweeper holds the row again.
- **Every copy has the same `event_id`**, derived rather than minted: a v7 whose time is `ended_at_ms` and whose random bits are the invocation id's with a fixed tag mixed in. Copies are not identical: each has its own envelope `timestamp`, and copies from two daemon runs name two `worker_id`s. Readers keyed on the id keep one, and not the same one:
  - the broker drops a copy it still remembers (`Nats-Msg-Id`, inside the stream's two-minute duplicate window);
  - the projection keeps one row, which each later copy it reads replaces, so it shows the latest copy's `timestamp`;
  - the ownership row keeps what the first copy folded wrote, and a later copy folds as a duplicate.

  Dated at the run's end, the id sorts where the run's own ending would have under invariant 1's fallback order.
- **The fold** is the ending it stands for, through the same cells of the ownership transition: no row, `in_flight` or `ambiguous` moves to that ending with the archive `pending`; a row already showing it is a duplicate; a row showing the other ending is a conflict, logged at error (at warn on a `failed`, archived row with no ender on record, as a drop from before the termination record left it), and keeps what it had; an operator's drop that came first, whose archive has not landed, gives way to it, as to the run's own ending. The row records the run as the one that ended it, at the time it ended (`ended_at_ms`), not this event's. When an operator releases a `stored_event_refused` row, the sweeper's `invocation.archived` moves the row to `archived` with the same ending. When a `payload_too_large` row fits after the limit is raised, the stored ending goes out under its original id and folds as a duplicate. A replay of the stream rebuilds the same row.
- **What it cannot reach:** a row whose `agent_id` or `invocation_id` cannot go on an event cannot publish this either. Such a run stays visible only through the sweeper's hold report in `fq doctor` and `fq status`, and its ownership row stays as it was.
- **Readers of `completed` and `failed` do not read it yet:** the summariser's outcome line, the turn list's closing entry, and the others that key on a run's own ending ([#1100](https://github.com/bricef/factor-q/issues/1100)).
- **Additive:** `schema_version` stays at 3. A build without this type reads it as `Unknown` and goes on; consumers halt only on an envelope version they cannot read.

### `invocation.archived`

Published by the worker after an invocation reaches terminal state, carrying the final state blob the control-plane writes into `invocation_archive`. Emitted *after* the terminal lifecycle event (`completed` or `failed`), in the same invocation chain.

```json
{
  "worker_id": "worker-001",
  "final_phase": "completed | failed",
  "final_state_blob": "eyJwaGFzZSI6ImNvbXBsZXRlZCJ9",
  "started_at_ms": 1716640123456,
  "terminal_at_ms": 1716640135789
}
```

**Design notes:**

- **Canonical position:** `... → completed|failed → invocation.archived → invocation.archive_acked`. See data-architecture.md §9.3.
- **`worker_id` rides on the payload, not the subject.** The subject is agent-scoped so the coordination consumer's existing `fq.agent.*.invocation.*` filter picks it up; the control-plane needs the `worker_id` to address the ack back at `fq.worker.{worker_id}.invocation.archive_acked`.
- **`final_state_blob` is opaque bytes, written as base64 text** ([#981](https://github.com/bricef/factor-q/issues/981)): the standard alphabet with `=` padding (RFC 4648 §4), the form Go's `encoding/json` and `base64 -d` decode without being told. The control-plane decodes it and stores the bytes as they were into `invocation_archive.final_state_blob`. Builds before #981 wrote serde's default for a byte vector, a JSON array of integers (`[123, 125]` where this build writes `"e30="`). Every reader in this build accepts that form too, for as long as a stream holds events written in it, and the writer never emits it; a value in neither form makes the event malformed. Neither `InvocationStateRow::state_blob` in the worker store nor `invocation_archive.final_state_blob` changed: both are SQLite BLOBs, never JSON.
- **Size.** Base64 takes four bytes on the wire for every three of state, where the integer array took two to four for each byte, about four for text, and the state is the whole conversation, tool results included. An archive is a fixed overhead of about 640 bytes plus that, so the largest state it can carry is about 786,000 bytes under a stock 1 MiB `max_payload` and about 12,580,000 under 16 MiB, counting the 63-byte `Nats-Msg-Id` header the broker counts with the body. In practice that is two tool results at the default 256 KiB cap and not three. A larger archive is refused by the broker (see [When a tool returns too much](../../guide/operating-the-daemon.md#when-a-tool-returns-too-much)).
- **An older build cannot read the text form.** A reader built before #981 meets a string where it expects an array, and the whole event is malformed to it. The project is pre-alpha and does not support running an older reader against a newer log (see [When the version moves](#when-the-version-moves)), but what such a build does is this:
  - Its durable consumers ack the event as malformed and count it. Its projection never records that archive event, and its coordination consumer neither archives the run nor acks it, which leaves the worker's sweeper to republish the archive in the form the running build writes.
  - Its tail readers fail on the event, and not only for that run. `turn.list` walks the agent's whole subject from the first sequence, so it fails for every invocation of that agent, and the dashboard's transcript page for that agent is down, until the event ages out of the stream or the build rolls forward. `event.stream` from a cursor below the event errors there without advancing, and `event.get` at its sequence errors.
  - Rolled back onto a stream that holds text-form archives, a build loses no run, archives none twice, and lets none stop the archive sweep, provided it has the held-row change ([#1022](https://github.com/bricef/factor-q/pull/1022)): a row that fits the broker only as base64 is held and reported until the build rolls forward. A build without that change stalls its archive sweeper on such a row, if the row was unacked at the rollback.

  In the other direction nothing is lost: a reader in this build that re-serialises an event it read — `fq events get --json`, the edge's `event.get` — writes the text form, whichever form the stream holds.
- **Idempotent on the receiver.** The control-plane's `insert_archive` is `ON CONFLICT(invocation_id) DO NOTHING`; a redelivered `invocation.archived` is safe.
- **The ownership row records the archive.** The coordination consumer sets the run's `coordination_invocation_owner.archive_state` to `archived` and its `worker_id` to the payload's. A row that has not recorded an ending yet takes the one `final_phase` names, ended by the run at `terminal_at_ms`, the time the run ended, not this event's, which is the hand-off's. An archive saying `completed` replaces an operator's drop whose archive had not landed, the same way, since the run reached its own ending; one saying `failed` makes the drop's ending final. Any other row that records an ending keeps it. An archive naming another ending is logged at error, or at warn only on a `failed`, archived row with no ender on record; on a row whose archive was pending, the row then keeps its ending while the archive record holds the other, so the two disagree with no operator involved ([#1024](https://github.com/bricef/factor-q/issues/1024), [#1070](https://github.com/bricef/factor-q/issues/1070)).

### `invocation.archive_acked`

Published by the control-plane on the worker-scoped subject after a successful (or idempotent no-op) `insert_archive`. Receipt tells the worker the archive row is durably written and the local `invocation_state` row can be deleted.

```json
{
  "worker_id": "worker-001"
}
```

**Design notes:**

- **Worker-scoped subject.** `fq.worker.{worker_id}.invocation.archive_acked` so each worker subscribes with a single filter on its own id. The coordination consumer does not double-consume the ack.
- **`invocation_id` rides on the envelope** — see ADR-0016 on payload vs envelope. The payload carries `worker_id` only as a defense-in-depth check on the receiving worker (the subject token already routes by `worker_id`).
- **Emitted on every successful insert, including the idempotent no-op.** Otherwise a redelivered `invocation.archived` would never re-trigger the ack and a worker that missed the first one would never clean up.
- **Subscription is core NATS, not durable JetStream.** Acks missed while the consumer is offline are recovered by the worker's retry sweeper republishing `invocation.archived` until a fresh ack arrives.

### `invocation.operator_recovered`

Published by `fq invocation drop` (and any future operator-issued recovery action): an operator asked for the run to be terminated. The coordination consumer records the request beside the run's outcome, and neither overwrites the other ([#1070](https://github.com/bricef/factor-q/issues/1070)):

- **A run that has not ended** (no ownership row, or one `in_flight` or `ambiguous`) ends `failed`, ended by the drop, provisionally, its archive `pending` (or `none`, below). The drop's own time is the ending's and the request's.
- **A run that has ended**, whoever ended it, keeps its outcome: a run that completed reads `completed`, one that failed by itself keeps its own failure. The request is recorded beside it. A run that failed in `setup` has no row, so a drop of it is folded as of a run that had not ended ([#1121](https://github.com/bricef/factor-q/issues/1121)).
- **The request** is the drop's own time, `requested_by` and `reason`, on `coordination_invocation_owner`. Only the first is kept; a second drop is a duplicate.
- **No archive record.** Archive records come only from the worker's `invocation.archived`, so the run's real final state is kept, and the record's `final_phase` agrees with the row. A drop's ending stays provisional until its archive lands: the run's own `completed` or `failed`, or an archive saying `completed`, replaces it, because the run reached its own ending first, and an archive saying `failed` makes it final. The row keeps the worker id it names, and no ack is emitted.

Whether the run had already ended when the drop was requested is read from the two times, `ended_at` against the request's, so a drop and the run's ending give the same record in whichever order they are folded. A row from before the record names no ender and is taken as the run's: a later drop records its request on it.

**A run whose row a drop finished.** When an operator's drop is folded into the worker's store, it marks the run's WAL row finished, and the archive sweeper may then hand the row off and delete it ([#1070](https://github.com/bricef/factor-q/issues/1070)). Whoever marks the row finished first decides the run's outcome: if the drop's mark lands first, the run counts as stopped by the drop even if the step already running then returns a final answer, and that answer is not the run's outcome. Such a run publishes no `completed`, no `failed` and no `invocation.archived` of its own; its archive is the sweeper's, from the row the drop finished. What its step in flight already did still goes out: a model call's `llm.response`, with its usage and cost, or its `llm.failure`, and a tool's `tool.result`. No spend figure is lost: when that call's own publish fails, the event stays on the call's row, and the sweeper publishes it before it hands the row off. It does not hand off a row whose run this daemon is still driving, since the step may yet keep such an event, and the archive's acknowledgement deletes the row ([#1199](https://github.com/bricef/factor-q/issues/1199)).

A live drop arms a halt that stops the run at its next step boundary, before it decides anything, or at its first write to its WAL row: a halt armed before that write stops the run before it, with no row, and one armed while it is under way stops the run as soon as the row has landed, before any model call. The run then marks its own row as the drop's fold does, once the drop is published, since the fold may have come before the row existed; that mark can land just after the drop's receipt. If that first write fails instead, the run stops with no row, and its trigger is not run again; so does a run whose first write failed before the halt, if the halt is armed while the run's drive is still ending, since the drive looks for a halt once more as it ends. Only a halt armed after that last look, in the instant before the drive ends, misses it: the drop is published, and the trigger is retried under a new id, as for any run whose first write fails. So this mostly matters where no halt was armed for the run, and for a step that fails after the drop's mark: the failure reaches the run with no boundary between, and the run publishes no `failed` for it. There is no window between the two marks. The run writes every ending into its row before publishing it, by a write that lands only on a row still in flight, the condition the drop's mark lands on too, so exactly one of them lands. When the drop's lands first the run publishes nothing of its own; when the run's lands first the drop's mark lands on nothing, and the run's own `failed` or `completed` is the ending.

**What a drop publishes before itself** ([#1169](https://github.com/bricef/factor-q/issues/1169)). A run whose drive ended at the publish of its last call's `llm.response` or `llm.failure`, to a bus fault or a stop, is left in flight with that event kept on the call's WAL row, and the call's cost on no event. A resume publishes it; a drop ends the run instead, and nothing resumes a finished row. So when the dropping daemon holds the run's row in flight and is not driving it, it first publishes what the rows keep, by the resume's own code: every kept `llm.response` and every kept sampling or elicitation call's `llm.failure`, letting each copy go once it is out ([#1167](https://github.com/bricef/factor-q/issues/1167)), and the kept `llm.failure` of a failed agent turn whose ending was not reached, found as a resume finds it (an agent turn's row closed failed, with no deferral stamped on it). Each is the very event, with its `event_id`, so a copy that had already reached the stream counts once, as a resume's does: the broker drops it inside its 120 s duplicate window, and the projection keeps one row past it. A kept event the broker would refuse for its size ends the run on the refusal's `failed`, as a resume would, and the drop then records its request beside that ending. If a publish fails, the drop is refused with nothing of it published, and the row keeps its copy for the next drop or the next start. A daemon that cannot read its worker store cannot check what a run's rows keep, so it refuses the drop of every run it is not driving, one with no rows there included; both refusals are internal errors, the daemon's failure and not the request's. A run the daemon is driving publishes its own events, as every live run does.

**What the archive sweeper publishes after a drop** ([#1199](https://github.com/bricef/factor-q/issues/1199)). Two drops publish nothing first and can still leave a call's event kept: a live drop, whose run finishes the step it is on after the drop and whose step's own `llm.response` or `llm.failure` publish can then fail, and a drop another daemon handled, which holds none of the run's rows. The fold of either marks the run's row finished on the daemon that holds it. That daemon's archive sweeper, before it hands off a finished row that stores no ending of the run's own, asks the runner to publish what the run's rows keep, by the same code as above, the very events with their `event_id`s; then it publishes `invocation.archived`. So a kept event goes out after the drop and before the run's archive. While that daemon's runner is still driving the run the sweeper waits, since the step under way may yet keep an event, and the archive's acknowledgement deletes the row. A publish that fails ends the sweeper's pass before the archive, and the row keeps its copy for the next pass. It asks only before the row's first archive: a sampling or elicitation call's event and an `llm.response` are let go from their rows once out, and a failed agent turn's `llm.failure`, which its row keeps for good, would otherwise go out again on every pass until the archive is acknowledged. A copy that had reached the stream already counts once, as above. A kept `llm.response` the broker would refuse for its size goes out without its parts, with the call's cost, as a resume's would ([#1017](https://github.com/bricef/factor-q/issues/1017)); the run has ended, so no `failed` follows it, and the row is handed off.

```json
{
  "action": "drop",
  "final_phase": "failed",
  "reason": "stuck on flaky network call",
  "requested_by": "admin",
  "archive": "pending",
  "totals": {
    "total_llm_calls": 2,
    "total_tool_calls": 1,
    "total_cost": 0.125
  }
}
```

**Design notes:**

- **`action` is `"drop"` in v1.** The field exists so future actions (`resume`, `requeue`) can be distinguished without minting a new variant.
- **`final_phase` is `"failed"` in v1.** A future `resume` would set `"completed"`.
- **`reason` is operator-supplied free-form.** Audit-only; consumers must not parse it. Omitted on the wire when absent.
- **`requested_by` is who asked for the drop:** the principal of the edge token the request came in on (`admin` for the daemon's own token, and for any token attenuated from it). It is a name, never the token, which is a credential. Absent means not recorded: a drop made in-process with no edge caller, or published by a build before the field. Omitted on the wire when absent.
- **`archive` says whether an archive of the run may follow the drop:** `pending` when it may, `none` when it will not, as the dropping daemon knew when it published. It is `none` only when the run has no row on that daemon's worker, none will be written there, and no archive is on record. For a run the daemon is driving, the halt's report decides whether a row is to come, and a halt that finds the run's first write under way is always `pending`. A value a later build adds reads as `unknown`. Absent on a drop published by a build before the field, which a reader takes as `pending`. Omitted on the wire when absent.
- **`totals` are the run's totals as the dropping daemon's worker rows record them** ([#1169](https://github.com/bricef/factor-q/issues/1169)), by the rule [`invocation.ending_held`](#invocationending_held)'s are: `total_llm_calls`, the agent turns that produced an outcome; `total_tool_calls`, the tool calls that completed; `total_cost`, the cost of every completed model call, sampling and elicitation included. No duration: the rows do not hold one. They are carried only when that daemon holds the run's row in flight and is not driving it, so the drop ends a run that will not move again, and its rows are the run's last word: a run that ended its drive at a fault, an ambiguous one, one deferred for a rate limit, or one queued for a worker permit, which the drop holds first. A call whose outcome no row records, as in an ambiguous run, is not in them; nothing records what it cost. **Absent means not known**, never zero: no row of the run is on that daemon's worker (it never started there, its row was handed off, or another daemon ran it); the run had already ended, and its own ending carries them; or the daemon was driving it, and the run finishes the step it is on after the drop goes out, so a figure taken at the drop would be short by that step's calls, with nothing to say so. Absent too on a drop published by a build before the field. Omitted on the wire when absent.
- **No cost report counts `totals`.** Each call's usage and cost went out on its own `llm.response` or `llm.failure`, and the cost queries sum only those. The projection gives the drop no cost column, as it gives a held ending none, so the figure cannot be summed beside the calls'. It is the run-level copy, for a reader of the run's ending: the summariser, the GitHub watcher and `fq-metrics` do not read the drop event, and the turn list gives every drop Round 0, with totals or without.
- **The coordination consumer reads `requested_by` and `archive`** ([#1070](https://github.com/bricef/factor-q/issues/1070)), and not `totals`. `requested_by` is the request's caller on the ownership row. A drop saying `none` of a run that had not ended leaves the row `failed` with its archive `none`, ended by the drop: none will come. A drop saying `pending`, nothing or a value this build does not know leaves it `pending`. On a run that has ended, `archive` changes nothing. `none` is not final: an `invocation.archived` that arrives later is recorded as on any `failed` row awaiting its archive, and the run's own `completed` or `failed` replaces the drop's ending, its archive `pending`.
- **Resume semantics are deferred.** The control-plane doesn't currently hold the worker's `state_blob` for ambiguous invocations; honest resume would require either enriching `invocation.ambiguous` with the blob or adding an operator-RPC to the worker. See the step-9 plan (`docs/plans/closed/2026-05-22-operator-cli.md`).
- **No ack.** Unlike `invocation.archived`, no worker is waiting to clean up. A late `invocation.archived` from a still-alive worker saying `completed` replaces the drop's provisional ending, since the run reached its own ending; once the drop's ending is archived `failed`, a later `completed` is a conflict, logged at error.

### `invocation.operator_resumed`

Published by `fq invocation resume` — the other half of the ambiguous-invocation exit, and the sibling of `invocation.operator_recovered` where progress is preserved rather than abandoned. The daemon durably completes each stuck tool dispatch with an interrupted result, then re-drives normal SafeReplay recovery; this event records which calls it closed.

```json
{
  "completed_call_ids": ["tool-01HXJ...", "tool-01HXK..."],
  "reason": "provider recovered; re-driving"
}
```

**Design notes:**

- **Audit-only, and published after the fact.** The WAL injection is the source of truth and has already committed by the time this goes out — a failed publish is warned about, never retried, because retrying it could not change what happened. That is why the resume reply carries `completed_call_ids` even when it reports failure.
- **The coordination consumer ignores it.** No ownership status follows from a resume: the invocation is being re-driven, and its eventual `completed`/`failed` is what moves the row.
- **`completed_call_ids` is the operator's receipt**, naming exactly the dispatches that were closed out. An empty list means the WAL held nothing stuck, which is itself worth seeing.

### `invocation_summary`

Published by the daemon's summary consumer (#216) — never by an agent — under the reserved sentinel `agent_id` of `"summary"`, with `invocation_id` binding the line to the summarised invocation. Subject: `fq.agent.summary.invocation_summary`.

```json
{
  "kind": "progress",
  "summary": "Fixing #7: tests green, opening the PR"
}
```

**Design notes:**

- **`kind` is `start` | `progress` | `outcome`.** `start` summarises the trigger payload (what work is expected), `progress` is a rolling update from the latest model turn, `outcome` is the final line on `completed`/`failed`.
- **Cost rides the envelope.** The summariser's own token usage and spend are attached as `envelope.cost` exactly as on `llm.response` — so `fq costs` (and the dashboard's per-model split) report the summariser as its own `summary` agent row, and no invocation's totals or budget are touched (operator overhead by design).
- **Reported everywhere, allocated nowhere (#466).** That splits the cost queries along one axis: a query that answers *what was spent* counts this event (per-agent, per-model, per-time-bucket), and a query that answers *what did this invocation cost* does not (`cost_by_invocation`, `cost_of_invocation`). Per-invocation figures therefore do not sum to the agent total, which is correct and must not be silently so: the aggregate carries the shortfall as `framework_cost` — engine spend no invocation caused — and `total_cost = <per-invocation costs> + framework_cost` holds for every agent. Zero for an ordinary agent, the whole row for `summary`.
- **Derived, not authoritative.** The projection maintains `invocation_summary` (current line per invocation, last write wins). A reprojection replays these events; the LLM is never re-called.
- **The summariser never writes into the invocation.** No WAL row, no conversation message — the reducer's resume/drain equivalence is untouched by construction.

### `system.startup`

```json
{
  "runtime_id": "01997c4e-9b1a-7c33-8f0d-2a5b6c7d8e9f",
  "version": "0.0.1",
  "nats_url": "nats://localhost:4222",
  "agents_loaded": 3,
  "pricing_entries": 12,
  "pricing_table": {
    "source": "litellm-main",
    "commit": "9c4f1b7a0e2d5836a1b0c9d8e7f6a5b4c3d2e1f0",
    "etag": "6f1a2b3c4d5e6f708192a3b4c5d6e7f8a9b0c1d2",
    "digest": "3f9a1c0b2d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8",
    "accepted_at": "2026-09-13T09:00:00Z"
  }
}
```

`pricing_table` is the provenance of the table this run accepted ([#735](https://github.com/bricef/factor-q/issues/735)): the configured source (`litellm-main` or `pinned:<sha>`), `commit` — the file's latest commit at fetch time, best-effort, from the GitHub contents API or named by a pin, absent where the API did not answer — `etag`, the raw URL's `ETag` for the blob actually fetched (absent where the response carried none), a SHA256 digest of exactly the bytes accepted — which are the bytes cached, and differ from what the source offered exactly when acceptance refused a change — and when it was accepted. Every cost record this run writes cites `<source>@<first 12 digest characters>`. Absent where no table was accepted at all, which is the empty-table case ADR-0004's startup guarantee refuses to run on anyway.

`commit` and `etag` are two fields rather than one because they answer different questions and a short hex `ETag` is indistinguishable in shape from a sha. **Neither identifies the table** — the digest does. The document is fetched from a CDN-cached raw URL and the commit is asked for at a later instant, so `commit` is the file's newest commit at fetch time and may be one ahead of the bytes; `etag` is the CDN's identifier for the bytes that did arrive.

`nats_url` is host and port only. The daemon refuses a `[nats] url` that carries a credential and takes the broker token from the environment variable `[nats] token_env` names, so this payload — served whole by `event.get` to any `read:event` holder — cannot contain one ([#540](https://github.com/bricef/factor-q/issues/540)).

System events share a sentinel `agent_id` of `"system"`; their envelope's `invocation_id` and `trace_id` are set to `runtime_id` so all events from a single daemon run share a correlation key. `parent_event_id` is always absent on system events.

### `system.shutdown`

```json
{
  "runtime_id": "01997c4e-9b1a-7c33-8f0d-2a5b6c7d8e9f",
  "reason": "ctrl_c | task_failed | error",
  "clean": true
}
```

### `system.task_failed`

A hosted task inside `fqd` (the projection consumer, the trigger dispatcher, the coordination consumer, etc.) exited with an error before a graceful shutdown was requested. The daemon then shuts itself down so operators don't unknowingly rely on a half-broken daemon.

```json
{
  "runtime_id": "01997c4e-9b1a-7c33-8f0d-2a5b6c7d8e9f",
  "task_name": "coordination_consumer",
  "error_message": "..."
}
```

### `system.recovery`

Emitted once per daemon startup with the counts of in-flight invocations classified by recovery category (see `docs/design/committed/data-architecture.md` §7.1).

```json
{
  "runtime_id": "01997c4e-9b1a-7c33-8f0d-2a5b6c7d8e9f",
  "worker_id": "worker-001",
  "safe_resume": 2,
  "safe_replay": 0,
  "ambiguous": 1,
  "total": 3
}
```

### `mcp_server_log`

A log record a connected MCP server emitted (`notifications/message`), bridged onto the bus by the daemon's notification drain (ADR-0020). Subject: `fq.system.mcp.log`.

```json
{
  "server": "github",
  "level": "warning",
  "logger": "rate-limiter",
  "data": { "message": "secondary rate limit; backing off 30s" }
}
```

**Design notes:**

- **Daemon-scoped, so it carries no agent or invocation.** Shared MCP servers outlive any one invocation and serve several agents; attributing their logs to whichever agent happened to be running when they spoke would be a fiction. This is why the event sits in the `fq.system.*` namespace rather than under `fq.agent.*`.
- **`data` is passed through as the server sent it.** The daemon does not reshape or validate the body — it is another process's log line, and the value of forwarding it is that it arrives unedited.
- **`level` is the MCP level name** (`"debug"` through `"emergency"`), not the runtime's own `tracing` vocabulary.

### `maintenance_run`

One maintenance task run, as it ended (<https://github.com/bricef/factor-q/issues/257>). Emitted by the daemon's maintenance consumer for every message it resolves off `fq.maintenance.>`, refusals included. Subject: `fq.system.maintenance`.

```json
{
  "task": "ping",
  "run_id": "fq-cron/maintenance-ping@2026-09-13T02:00:00Z",
  "outcome": { "status": "succeeded", "detail": "pong" },
  "duration_ms": 1
}
```

`outcome` is one of three, tagged by `status`:

| `status` | Fields | Meaning |
|---|---|---|
| `succeeded` | `detail` | The task ran and reported success; `detail` is its own one-line account. |
| `failed` | `error` | The task ran and failed. The run is over — the message is acked, and the next scheduled fire is the retry. |
| `refused` | `reason` | Nothing ran: the subject named no task this build has a registry entry for. The durable filters on `fq.maintenance.>`, so the reachable shapes are an unknown name and a dotted tail (`fq.maintenance.a.b` is not a task name with a dot in it); a subject outside the prefix cannot arrive. |

**Design notes:**

- **Daemon-scoped**, like `system.startup` and `mcp_server_log`: maintenance is the runtime's own housekeeping, tied to no agent and no invocation.
- **`task` is a string, not the daemon's task enum.** A refusal has no enum value to name, and the operator reading it needs to see what was actually published.
- **`run_id` is what makes a redelivery distinguishable from a second run**: the publisher's `Nats-Msg-Id` (fq-cron sets `fq-cron/<job>@<slot>`), or `seq:<stream sequence>` when the message carried none. One run id produces exactly one of these events — a suppressed redelivery emits nothing — which is what makes "the task did not run twice" answerable from the log alone.
- **`duration_ms` is zero on a refusal**, because nothing ran.

### `operator_signal`

A component of the daemon saying an operator should look at something ([#736](https://github.com/bricef/factor-q/issues/736)). Subject: `fq.system.operator_signal`.

```json
{
  "severity": "notification",
  "kind": "pricing.change_refused",
  "summary": "moonshotai/kimi-k3 input price moved 6.2x; kept the prior price",
  "detail": {
    "model": "moonshotai/kimi-k3",
    "field": "input_cost_per_token",
    "old": 6e-7,
    "new": 3.7e-6,
    "ratio": 6.17,
    "rule": "drift_bound"
  },
  "references": {
    "agent_id": "corpus-agent",
    "invocation_id": "01990000-0000-7000-8000-000000001000",
    "url": "https://github.com/BerriAI/litellm/commits/main"
  }
}
```

`detail`, `resolves` and `references` are omitted entirely when empty. Only `severity`, `kind` and `summary` are always present.

**Resolving a signal.** An alert is **open** until a later signal resolves it. A signal resolving another names it by `envelope.event_id`:

```json
{
  "severity": "notification",
  "kind": "pricing.stale",
  "summary": "the pricing table refreshed; the staleness alert is resolved",
  "detail": {
    "last_refresh_ms": 1788000000000
  },
  "resolves": "01990000-0000-7000-8000-000000000028"
}
```

- **A recovery is normally a notification resolving an alert** — the end of an alarm is not itself alarming — and it names the **same `kind`** as the signal it resolves: the topic has not changed, only its state. The severity column in the registry below is therefore the severity a kind is *raised* at.
- **A notification may be resolved too**, by whatever answers it; nothing about `resolves` is specific to alerts.
- **Nothing validates the id.** The producer holds it because it published the signal it is now closing, and a claim about the log is answered by reading the log — the same reason the daemon never parses `detail`.
- **The index reads it as an edge, in both directions.** The projection stores `resolves` on the signal's row (`operator_signals.resolves`, indexed) and answers `resolved_by` — the first later signal naming this one — as a correlated lookup. `operator_signal.counts`' `open_alerts` is `severity = 'alert' AND NOT EXISTS (a row resolving it)`, which is what makes the home page's number one that can fall ([#736](https://github.com/bricef/factor-q/issues/736)). A resolution is not a deletion and not an acknowledgement: the resolved signal stays on the record, stays listed, and stays exempt from the sweep if it is an alert.

**The two severities**, which are the contract the dashboard's pane implements and the operator guide records:

| Severity | What it means |
|---|---|
| `notification` | Handled during normal hours and looked at by the operator; it may also travel to a Slack channel or similar. A deploy that succeeded is a notification, and so is a refused pricing change — the daemon carries on at the prior price. |
| `alert` | Reaches the operator out of hours, escalates, and requires human intervention: the system cannot recover from it on its own. A service that has stopped accepting requests with no graceful recovery path is an alert. |

**The kind registry.** A kind is `<source>.<name>` — lowercase `[a-z0-9_]` segments, at least two — and the first segment is the component that owns it. Every kind is spelled once, in `fq_ops::events::operator_signal::kinds`, and documented here; a producer mints one through `SignalKind::registered`, which takes registry entries and nothing else.

| Kind | Severity | Producer | `detail` |
|---|---|---|---|
| `pricing.change_refused` | `notification` | Pricing acceptance ([#735](https://github.com/bricef/factor-q/issues/735)) | `model`, `field` (the upstream field name), `old` and `new` (per token, as the source states prices; `old` is absent where the last accepted table priced nothing for that field — a model judged at admission, or a category it did not price), `ratio` (absent where the change has no ratio, for the same two reasons), `rule` (`drift_bound` or `zero_price`). One per model per load — and per *run*, so a daemon that restarts between a refresh and its ack re-runs the refresh and repeats these with new envelopes |
| `pricing.fetch_failed` | `notification` | The pricing load ([#735](https://github.com/bricef/factor-q/issues/735)) | `error`. The daemon is serving the last table it accepted. **Edge-triggered**: raised on the first load of a failing episode and not again while it holds; the first load that fetches again publishes a `pricing.fetch_failed` notification carrying `resolves` and no `detail` ([PR #745](https://github.com/bricef/factor-q/pull/745)) |
| `pricing.stale` | `alert` | Pricing acceptance ([#735](https://github.com/bricef/factor-q/issues/735)) | `last_refresh_ms` (epoch ms of the last acceptance), `window_hours`. **Edge-triggered**: raised once when the accepted table crosses `max_age` and not again while it stays there; the first load that accepts a document publishes a `pricing.stale` *notification* carrying `resolves` and no `detail`, which is what closes the alert. A daemon restart while the table is stale opens a new episode — the memory is in the process — so an alert raised by a previous run stays open ([PR #745](https://github.com/bricef/factor-q/pull/745)) |
| `maintenance.run_failed` | `notification` | The maintenance consumer ([#344](https://github.com/bricef/factor-q/issues/344)) | `task`, `run_id`, `error` (the task's own message), `duration_ms`. One per failed run, never on a redelivery within one daemon's lifetime; a restart between the run and its ack loses the in-process ledger, so the re-run repeats it. A *refused* task raises nothing |
| `deploy.succeeded` | `notification` | Reserved — the deploy message ([PR #707](https://github.com/bricef/factor-q/pull/707)) reaches Pushover today and becomes this event's second producer | `build`, `compare_url`, the commit list the message names |

Adding a kind is three steps and no schema change: a `pub const` in `kinds` listed in `kinds::REGISTERED`, a row in this table naming its severity and its `detail` fields, and the producer.

**Design notes:**

- **One event type, a registry of kinds.** The producers are unrelated components; the readers — the pane, the detail page — do the same thing with all of them, which is show a person a line, a severity and some particulars. A variant per producer would make every new signal a schema change and an arm in every exhaustive match in the tree, to say something the vocabulary already says.
- **The source is the kind's first segment, not a second field.** A payload carrying both `source: "pricing"` and `kind: "pricing.change_refused"` spells one fact twice, and two spellings of one fact drift — the failure the subject vocabulary was consolidated to stop, one layer up. The pane's source filter reads the prefix.
- **Daemon-scoped, so the envelope names the runtime.** The component that raised the signal is a part of the daemon rather than a step of somebody's invocation, so putting a concerned agent in `envelope.agent_id` would attribute a daemon's observation to whichever agent happened to be running — the fiction `mcp_server_log` refuses for the same reason. What the signal concerns rides `references`: present when there is an invocation or a page to open, absent otherwise, and never a claim about where the event came from. The identities there are spelled `agent_id` and `invocation_id`, exactly as the envelope spells them, so joining a signal to the invocation it concerns is reading one key rather than two that happen to mean the same thing.
- **One subject, not one per source.** The variable token in every other namespace is a scope identity — an agent, a worker — and the trailing tokens are the closed type vocabulary. `fq.system.operator_signal.<source>` would put an open-ended producer name in that position, so every new producer would mint a subject nothing had written down, and it would buy a wildcard that selects on source alone while the pane selects on severity and source together. Kind segments are nonetheless validated tightly enough to be legal subject tokens, so a later per-source subject needs no re-validation of the log.
- **`detail` is producer-defined and never parsed by the runtime.** The pane renders it and a person reads it; what each kind puts there is documented in the registry above, which is the contract a reader relies on rather than a schema the daemon enforces.
- **Open and resolved is a relation between events, not a field on one.** There is no `status` a later writer mutates: ADR-0026 makes the log the system of record, so "this alert is closed" is a second event naming the first, and the count of open alerts is a fold over the log rather than a row anyone edits. Without it the count could only ever grow — a week of a broken upstream would read as twenty-eight things to act on, none of which could ever close — and a count that only grows is one nobody reads.
- **Rides the event log, with the log's retention.** ADR-0026 makes the log the system of record, and 30 days is enough for notifications. Alerts are rarer and worth keeping longer than the log does; the projection that outlives the log for them is part of the pane's work ([#736](https://github.com/bricef/factor-q/issues/736)), not of this vocabulary.
- **Not the fan-out.** `ops/dogfood/notify.sh` still sends what it sends to Pushover. Nothing here delivers a signal anywhere; it records that one was raised, so the pane can show it and a future fan-out consumer can read it.

## Invariants

The following invariants hold across the event stream and are assumed by consumers:

1. **Events within one `invocation_id` are totally ordered** by the envelope chain. Sorting by `event_id` (UUID v7 is time-sortable) is a good fallback; following `parent_event_id` is authoritative.
2. **Every invocation starts with a `triggered` event** and ends with either `completed` or `failed`. The `triggered` event is the chain root (`parent_event_id` absent). A run whose own ending the worker holds ends on the stream with [`invocation.ending_held`](#invocationending_held) instead, outside the chain, until the held ending goes out, if it ever does ([#1071](https://github.com/bricef/factor-q/issues/1071)).
3. **Every `llm.request` is followed by `llm.dispatched`, then exactly one
   terminal outcome — `llm.response` on success, `llm.failure` on a provider
   or validation error** — all three bearing the same `call_id`.
   Provider-level retries happen below this boundary (`RetryingLlmClient`)
   and are not event-visible, so one request yields one outcome. The
   invariant is keyed on `call_id`, not on invocation: an invocation may
   contain several `llm.failure` events, because a failed *sampling* or
   *elicitation* call declines the server's request without ending the
   agent's invocation, while a failed *agent turn* additionally emits
   `failed`. One exception: when the daemon stopped before a failed
   call's `llm.dispatched` went out, an agent turn's or a sampling or
   elicitation call's, the resume, or an operator's drop of the run,
   publishes the call's `llm.failure` alone, from the copy its WAL row
   keeps, so the trail holds no `llm.dispatched` for that call, and the
   `llm.failure`'s `parent_event_id` names the one that never went out
   ([#1108](https://github.com/bricef/factor-q/issues/1108),
   [#1167](https://github.com/bricef/factor-q/issues/1167),
   [#1169](https://github.com/bricef/factor-q/issues/1169)). A resume, a
   drop or the archive sweeper can publish a call's `llm.failure` or
   `llm.response` again, from that copy: the same event, with the same
   `event_id`, so keyed on `event_id` the call still has one outcome
   ([#1168](https://github.com/bricef/factor-q/issues/1168),
   [#1199](https://github.com/bricef/factor-q/issues/1199)). The
   sweeper's copy comes after the drop that finished the run, and before
   the run's `invocation.archived`.
   An `llm.response` the broker refused whole goes out without its parts
   under that same `event_id`, so it is the call's one outcome too
   ([#1017](https://github.com/bricef/factor-q/issues/1017)).
4. **Every `tool.call` is followed by `tool.dispatched` then `tool.result`.** Tool failures surface as `tool.result` with `is_error: true`, not as missing results. Both this invariant and the one above hold unconditionally: `ReducerRunner` is the only implementation of the `Worker` trait, so every invocation goes through the WAL and there is no dispatch-free path left to carve out.
5. **`envelope.cost` is present on `llm.response` events that bill, and on
   `llm.failure` events where the provider's usage was recoverable** (an
   empty completion). It is *absent* — never zeroed — when usage is
   unknown, so `total_cost IS NULL` continues to mean "no known spend"
   rather than "zero spend". There is no separate cost event.
6. **`config_snapshot` in `triggered` is immutable for the invocation.** Config changes during an invocation are ignored; they apply to the next invocation.
7. **`invocation.ambiguous` is emitted by the worker on startup** for any invocation whose WAL classification returns "ambiguous" — or whose automatic resume could not be carried out, leaving it in flight or its row unreadable (`stuck_entity: "recovery"`). A resume that returns an error after the run reached its terminal event does not emit it. It fires at most once per invocation across restarts (the worker store's `ambiguous_reported_at` stamp). The chain root for that emission is the new event itself (`parent_event_id` absent — recovery starts a fresh chain; see the recovery rationale in `data-architecture.md` §3.4).
8. **`invocation.archived` immediately follows the terminal lifecycle event** (`completed` or `failed`) in the same invocation chain. The worker's retry sweeper may republish `invocation.archived` if the control-plane ack does not arrive; republishes keep the same `invocation_id` and the control-plane's insert is idempotent on it. If the terminal event's publish itself was lost — a `completed`, or the `failed` of a run that had started — the sweeper republishes it first, from the copy the worker stored with the terminal row: the same event, `event_id` and `timestamp` included, so a consumer deduplicating on `event_id` sees it once. `invocation.archive_acked` is the control-plane's reply on the worker-scoped subject and closes the hand-off. When the sweeper holds that stored event instead, it publishes `invocation.ending_held` in its place, and `invocation.archived` follows only once an operator releases the row.
9. **`invocation.operator_recovered` is operator-initiated** and rooted on its own envelope (the operator's `fq` process is not the original worker, so the chain is fresh). The ending it sets on a run that had not ended is provisional: the run's own ending, or an `invocation.archived` saying `completed`, replaces it until its archive lands `failed`. It never rewrites an ending the run had already reached.
10. **`worker.orphaned` fires exactly once per alive→stale transition** — the coordination sweep's conditional store update consumes the transition, and a publish failure after that is logged, not retried (at-most-once; the stale row remains visible via `fq workers list --stale-only`). The row is not kept forever: the daemon's retention sweep deletes stale registrations older than `state.stale_worker_retention_days` (default 7 days), but never one that still owns `in_flight` or `ambiguous` invocations.
11. **`invocation.stuck` fires once per crossing, not once per sweep tick.** The sweep records the step boundary it flagged an invocation at, so a row that is still stuck at that same boundary is not re-reported; a row that advanced and then stalled again is. The memory is in-process and deliberately not durable — a restart re-reports whatever is still stuck, because the WAL row is the condition's source of truth and the event is only its notice.
12. **A payload field added after events exist is optional on read, and
    only for that reason.** Deserialisers accept its absence and readers
    treat absence as "not recorded", never as a default value that could
    be mistaken for a recorded one — the log is append-only, so a
    required addition breaks replay of everything already written and
    refuses events from peers that predate it. (This is a rule the tree
    has already paid for once: a required `EventView::seq` broke the
    dashboard.) It is *not* licence to write the field inconsistently:
    every producer of the new shape writes it. `trigger_id` on
    `triggered` is the current instance.

## Storage and Retention

- All events are published to JetStream streams with file-based persistence.
- Retention policy is `LimitsPolicy` with a `MaxAge` of 30 days by default. Operators can change the event stream window with `[events] max_age` in `fqd.toml`; the daemon applies it to new and existing streams at startup.
- Events are projected into SQLite for complex queries.
- The projection store is a read-optimised view, not the source of truth. Events can be re-projected from the NATS stream at any time.

### Retention and the trail's lifetime

The event trail has no payload-bearing system of record beyond JetStream retention. The projection is a long-lived but lossy, derived view, and the invocation archive keeps outcomes rather than the trail that produced them.

| Surface | Lifetime | What survives and record status |
|---|---|---|
| NATS `fq-events` | 30 days by default (`[events].max_age`) | Complete payload-bearing event trail; deleted after retention. The trigger and advisory streams keep messages for 24 hours, fixed independently. |
| SQLite projection (`events`) | 30 days by default (`[state].retention_days`); cost-bearing rows kept indefinitely | Typed columns only, without event payloads. The daemon prunes it on the scheduled retention sweep, except rows carrying `total_cost` (`llm_response`, `llm_failure`, `invocation_summary`) — cost accounting is a primary platform concern and spend figures must survive retention. |
| SQLite projection (`operator_signals`) | notifications on the same `[state].retention_days` window; **alerts kept indefinitely** | The whole signal — severity, source, kind, summary, structured `detail` and references — so the dashboard's notifications pane needs no hop back into the log. Alerts are the sweep's one *predicate* exemption (every other exemption is structural, a table the sweep never names): the record that the system could not recover on its own and a person had to intervene outlives the log it arrived on, and past stream retention this table is its only copy. |
| `invocation_archive` in `control-plane.db` | 30 days by default — the same `[state].retention_days`, keyed on `archived_at` | Per-invocation final phase, final reducer-state blob and timestamps; not the event trail. Non-rebuildable while it lives, and swept on the same tick as the projection above. |

**No CAS archive appears in that table, because none is wired up.**
[ADR-0026](../../adrs/accepted/0026-event-log-system-of-record.md) accepted a
dedicated content-addressed archive service as the event log's system of
record; it has not been built. No runtime crate depends on `fq-store`, and
`fq-cas` ships as a standalone binary the daemon never calls. What holds
invocation outcomes today is the control-plane table above, expiring on the
same 30-day clock as everything else — so nothing here outlives retention
except the cost-bearing projection rows. Read ADR-0026 as the direction, not
as a durability guarantee you already have.

After a projection sweep, replaying the retained NATS stream is the supported recovery path and can recover only events still inside JetStream retention. Events older than stream retention are gone by design; the projection intentionally does not preserve typed rows past that boundary. The replay is first-class now: the projection carries a schema version and rebuilds itself from the stream when it changes, and `fq projection rebuild` does the same on demand, carrying the sweep-exempt rows across so no spend is lost (see [storage-and-scaling.md](storage-and-scaling.md#schema-versioning-a-bump-is-a-rebuild)). Replay from an archive beyond retention needs the event log's archive service ([ADR-0026](../../adrs/accepted/0026-event-log-system-of-record.md)), which is not built.

A second class of row now outlives the stream for the same reason spend does: **an alert is never swept**. Its whole payload is in the projection, so `projection.db` is the only copy of an alert once its event has aged out — the same backup obligation the cost rows already carry, and the same rebuild story, since a rebuild carries every `operator_signals` row across and the replay refreshes whichever the stream still holds.

Three consumer consequences follow. First, **cost figures are exempt from the sweep**: rows with `total_cost` set are retained indefinitely, so all-time spend totals (dashboard cost pages, `fq costs`) and per-invocation cost display survive retention by design. Second, non-cost aggregates computed from projected events — event counts, failure tallies — cover at most the retention window, not all time. Third, the retained cost rows are deliberately *not* rebuildable once older than stream retention: the projection is their only copy, so `projection.db` must be included in backups; a durable re-sourcing of cost aggregates (per ADR-0026's outcome-record direction) remains open as follow-up work. For non-cost rows, keep `[state].retention_days` at or below the NATS stream retention — a longer window re-creates the sole-holder inversion this sweep exists to remove.

## Open Questions

- **Cross-incarnation chain stitching.** Recovery re-emits start a fresh chain (`parent_event_id` absent), except after an event a resume publishes again from the worker's store: a lost `llm.failure` or `llm.response` keeps its own parent, in the crashed incarnation's chain, and the resumed run's events chain on from it ([#1108](https://github.com/bricef/factor-q/issues/1108), [#1168](https://github.com/bricef/factor-q/issues/1168), [#1167](https://github.com/bricef/factor-q/issues/1167)). If audit code ever needs to thread the pre-crash and post-recovery chains together, an optional `envelope.recovered_from_event_id: Uuid` could be added.
- **Binary payloads.** Large tool outputs inflate event sizes. Options: compression, reference-by-hash to an object store, truncation with a pointer. Deferred until it's a problem.
- **Schema evolution past v2.** When a breaking change is needed, the version field and per-payload `schema_id` give us the substrate; the migration story (rolling upgrades, multi-version consumers) is a separate design.
- **Cross-agent graph events.** When multi-agent graph orchestration arrives, events like "edge fired" or "node spawned" need their own types. The `trace_id` field is reserved for that.

## Changelog: v2 → v3

Breaking, with no wire-format compatibility shim, on the same grounds as v1 → v2: factor-q is pre-alpha with no external consumers, and STATUS.md puts compatibility, migration and rollback explicitly out of scope. v2 events do not parse against v3 deserialisers or vice versa. Persisted reducer state breaks with them, so in-flight invocations do not survive the upgrade — that is accepted, but it must **fail loudly** rather than mis-parse.

Decided by [ADR-0034](../../adrs/accepted/0034-reasoning-as-a-content-part.md); motivation and the provider analysis are on [#437](https://github.com/bricef/factor-q/issues/437).

| Change | Reason |
|---|---|
| `schema_version` bumped 2 → 3 | Marks the wire-format break. |
| `Message` becomes an enum over turn kinds — `system` / `user` / `assistant` / `tool_results` — replacing `{role, content, tool_calls, tool_call_id}` | The turn kind is the variant, so the role is carried by the type. Deletes four states the old shape left representable, including a tool message with no correlation id. |
| `llm.response` replaces `content` + `tool_calls` with an ordered `parts` list | Every provider returns an ordered part list for an assistant turn; a single `Option<String>` beside a call array cannot represent one, and had nowhere to put reasoning. |
| Assistant parts are `text` / `reasoning` / `tool_call` | The parts an assistant turn can hold. A response is an assistant turn, so it takes this part type and cannot contain a tool result. |
| A `reasoning` part carries its producing `model` | Reasoning is model-tied; the cross-model strip keys on it. |
| A `reasoning` part is `plain` / `signed` / `opaque` | The three shapes providers actually return. `opaque` exists so a part we cannot render is still recorded as *present*: absence and opacity are different facts. |
| One turn's tool results are one `tool_results` message | Matches the Anthropic wire shape, where `tool_result` blocks are batched in a single turn. Made the correct shape expressible; the harness kept one message per result until the row below. |
| *(2026-09-05, [#511](https://github.com/bricef/factor-q/issues/511))* The harness emits the batched form: a parallel turn's results go out as one `tool_results` message, in the order of the calls in the assistant turn | Behaviour, not shape — v3 already carried it. Ordered by the calls rather than by the host's completion order, because the provider verifies each `tool_result` against the `tool_use` it answers and the reducer is the only party holding both; a result set that does not answer the turn's calls exactly is a host protocol error, not something to send on. |
| *(2026-09-05, [#600](https://github.com/bricef/factor-q/issues/600))* An `opaque` token may be a bare continuity token, `{"type": "thought_signature", "signature": …}`, beside the provider-block form | Behaviour, not shape — `opaque` was already any JSON token. Gemini returns its signature with no text and no surrounding block; the runtime mints this wrapper so the log says what it holds and the adapter replays it as a signature part rather than a block. |
| `usage` gains `reasoning_tokens` (additive, defaults to 0) | Splits `output_tokens` into thought-vs-spoken. A decomposition, not a new charge — `total_cost` is unchanged. |
| *(2026-09-05, [#546](https://github.com/bricef/factor-q/issues/546), [#278](https://github.com/bricef/factor-q/issues/278))* `llm.failure.error_kind` gains `rejected` and `timeout` (additive), and `rate_limited` is produced for a 429 | The runtime classifies a failed call by the provider's status and by its own new deadline, instead of flattening everything but auth into `request_failed`. A consumer switching on the old set sees two new strings, and one it had never received. |
| *(2026-09-06, [#547](https://github.com/bricef/factor-q/issues/547))* `tool.result.error_kind: timeout` becomes reachable, and `invocation.failed.error_kind: tool_error` is now also produced for a run of them | No shape change — both strings were already declared. Before this, only `exec` had a deadline and it reports its own timeout as an ordinary `is_error` result, so nothing ever emitted the `timeout` tool kind. A consumer switching on the set sees a value it had never received. |
| *(2026-09-06, [#37](https://github.com/bricef/factor-q/issues/37))* A new event type, `invocation.stuck`, on `fq.agent.{agent_id}.invocation.stuck` | Additive. `schema_version` stays at 3: the `Unknown` landing pad means an older reader takes the envelope and no typed payload rather than failing, which is what adding a type was made safe for. |
| *(2026-09-06, [#37](https://github.com/bricef/factor-q/issues/37))* `worker.heartbeat` gains `last_step_at_ms` (nullable, optional on read) | The newest `invocation_state.updated_at` across the worker's in-flight work. A beat reported process liveness only, so a worker wedged inside one invocation kept beating and never looked stale (review finding F). Nullable because a worker with no in-flight work has no boundary to report, and so does one whose WAL could not be read. |
| *(2026-09-06, [#536](https://github.com/bricef/factor-q/issues/536))* `usage.reasoning_tokens` and `cost.reasoning_tokens` become optional: absent where the provider reported no thought-versus-spoken split, present — `0` included — where it did. Supersedes the "defaults to 0" row above | An unreported split and a reported zero are different facts, and a count defaulting to 0 conflated them: every Anthropic call recorded `0`, indistinguishable from a model that did no thinking. `schema_version` stays at 3 — the key was already optional on read. No shim: a v3 event written before this that carried the defaulted `0` now reads back as a reported zero, and the projection records that history as NULL rather than guess. |
| *(2026-09-14, [#681](https://github.com/bricef/factor-q/issues/681))* `usage` gains optional `cache_write_5m_tokens` and `cache_write_1h_tokens` | Preserves Anthropic's cache-creation TTL split so one-hour writes use their higher table rate. Both decompose `cache_write_tokens`; when absent, the undifferentiated total retains five-minute pricing. Additive, so `schema_version` stays at 3. |
| *(2026-09-09)* `cost.reported_cost` (additive, optional): what the provider itself said the call cost, in USD — OpenRouter's `usage.cost` | The computed `total_cost` is a table rate applied to token counts and cannot see a gateway's fee, a cache discount, or which upstream the gateway chose; the provider's own figure can, and is the one to reconcile against. Absent where the provider reported nothing, which is not `0`. `total_cost` is unchanged — budgets are enforced on it, and it needs a rate before the call. `schema_version` stays at 3. |
| *(2026-09-10, [#409](https://github.com/bricef/factor-q/issues/409))* `schema_version` is now **read**, not only written: a reader refuses any version outside its supported set — `{3}` today — before it looks at the body, as a distinct error from malformed JSON, and a durable consumer halts on one rather than acking it. See [How a reader treats the version](#how-a-reader-treats-the-version) | No shape change; `schema_version` stays at 3. Before this the field was stamped on every event and inspected by nothing, so a replay across a version boundary — a rebuild of the projection from a stream holding v2 history — acked every unreadable event as poison and completed silently incomplete. Now it stops at the first one and says so. |
| *(2026-09-10, [#278](https://github.com/bricef/factor-q/issues/278))* A new event type, `invocation.deferred`, on `fq.agent.{agent_id}.invocation.deferred`, with `{ reason, model, retry_after_ms }` | Additive, like `invocation.stuck`; `schema_version` stays at 3. A rate limit the retry layer gave up on used to end the invocation in `failed` (`llm_error`); it now ends the *attempt* in this event, with the row left in flight for a resume. A consumer folding `llm.failure` into "the invocation failed" sees a rate-limited failure that is followed by this rather than by `failed`. |
| *(2026-11-12, [#952](https://github.com/bricef/factor-q/issues/952))* `failed` gains an optional typed `detail`, tagged by `kind`; its first kind is `payload_too_large`, with `{ event_type, size_bytes, limit_bytes }` | The facts behind a failure — which event, how big, what limit — existed only as numbers inside `error_message`, so a reader that wanted them had to parse prose. Additive, so `schema_version` stays at 3: the key is absent when there is no detail, an older reader ignores it when there is, and a reader that does not know a detail's `kind` reads it as `unknown` rather than failing the event. Nothing emits one yet; [#828](https://github.com/bricef/factor-q/issues/828) is the first producer. |
| *(2026-11-13, [#981](https://github.com/bricef/factor-q/issues/981))* `invocation.archived` writes `final_state_blob` as padded standard base64 text instead of a JSON array of integers; readers accept both | The array took about four bytes on the wire for each byte of state, so the archive of a run that read one tool result at the 256 KiB cap was larger than a stock broker's 1 MiB `max_payload`. Base64 takes four for every three. `schema_version` stays at 3, by the rule in [When the version moves](#when-the-version-moves): every event already on the stream still reads, because the readers take the array as before, and the corpus keeps an archive in that form under `v3/superseded/` to hold them to it. It is the first v3 change that replaces what a writer emits rather than adding to it. The reverse does not hold: a reader built before this cannot parse an archive in the new form (see [`invocation.archived`](#invocationarchived)). |
| *(2026-11-13, [#828](https://github.com/bricef/factor-q/issues/828))* `failed.error_kind` gains `payload_too_large`, the first producer of the `payload_too_large` detail: a run that publishes an event over the broker's `max_payload` ends with one `failed` of this kind instead of leaving its row in flight | The refusal used to be a transient bus error with no terminal event. The trigger had been acked, so nothing redelivered it, and every start resumed the run into the same refusal and reported it ambiguous. A value added to a closed set, so `schema_version` stays at 3, by the rule in [When the version moves](#when-the-version-moves). A reader built before this cannot parse a `failed` of the new kind, since `error_kind` has no fallback (see [`failed`](#failed)). |
| *(2026-11-18, [#1024](https://github.com/bricef/factor-q/issues/1024))* `failed.phase` is `setup` exactly when the run never made its first WAL write | Three failures before the first WAL write used to carry the phase of what was under way: a host notice queued before the first step and too large for the broker (`reducer`), a reducer whose first step errors (`reducer`), and an unavailable-MCP refusal whose own `failed` was too large (`reducer`). They are `setup` now. No `failed` for a run that has made its first WAL write is `setup`. No value is added or removed, so `schema_version` stays at 3. Events already on the stream keep the phase they were published with, so a reader of those can meet a `failed` in another phase for a run that never started. |
| *(2026-11-18, [#1070](https://github.com/bricef/factor-q/issues/1070))* A run whose WAL row an operator's drop finished publishes no ending of its own | A run holding no halt for the drop could publish `completed` and `invocation.archived` after the drop had finished its row, or re-create a row the archive hand-off had deleted, which the next start resumed; and a step failing after a live drop published the run's own `failed`. Now no `completed`, `failed` or `invocation.archived` of the run's own follows the drop's mark, except a mid-step `failed` and the `invocation.archived` after it when the mark lands between the run's read of its row for that `failed` and its own mark. The step's `llm.response`, `llm.failure` and `tool.result` still go out. No field changes, so `schema_version` stays at 3. |
| *(2026-11-18, [#1071](https://github.com/bricef/factor-q/issues/1071))* A new event type, `invocation.ending_held`, on `fq.agent.{agent_id}.invocation.ending_held`, with `{ outcome, ended_at_ms, started_at_ms, worker_id, reason, totals? }` | A run whose stored `completed` or `failed` the archive sweeper held, refused by this build or by the broker for its size, never told the control plane that it ended, so its ownership row read `in_flight` or was absent. The sweeper now publishes this in its place, and the coordination consumer folds it as that ending. Additive, like `invocation.stuck`; `schema_version` stays at 3. Its `event_id` is derived from the run's ids and end, so every copy carries the same id; copies differ in their `timestamp` and, across daemon runs, in `worker_id`. |
| *(2026-11-19, [#1070](https://github.com/bricef/factor-q/issues/1070))* A started run's mid-step `failed` is stored in the write that marks its row finished, and published only if that write landed | A drop's mark that landed after the run had read its row for a mid-step `failed`, and before the run's own mark, let the run's own `failed` and `invocation.archived` out after the drop; that exception to the row above is gone. And a `failed` whose publish was lost left the row in flight, for the next start to resume the run; the archive sweeper now republishes it, the same event, as it does a lost `completed`. No field changes, so `schema_version` stays at 3. |
| *(2026-11-19, [#1070](https://github.com/bricef/factor-q/issues/1070))* `invocation.operator_recovered` gains optional `requested_by` and `archive` (`pending` or `none`) | Who asked for a drop, and whether its run's archive can still come, are known only to the daemon that publishes it, so it records them on the event, for the fold that will record the termination request and settle a drop whose archive never comes. Both are optional and omitted when not recorded, so `schema_version` stays at 3, by the rule in [When the version moves](#when-the-version-moves): every event already on the stream still reads. A reader that does not know an `archive` value reads it as `unknown`, and a reader built before this ignores both. Nothing reads them yet. |
| *(2026-11-19, [#1070](https://github.com/bricef/factor-q/issues/1070))* A drop whose `invocation.operator_recovered` says `archive: none`, of a run that had not ended, leaves its ownership row `failed` with its archive `none` and writes no archive record | The drop's own empty record said the run's state was archived when none ever would be, and a row whose archive never came had no way to say so. `none` is not final: an archive that arrives is recorded, and the run's own ending replaces the drop's. Behaviour, not shape: no field changes, so `schema_version` stays at 3, and a drop without the field is folded as before. |
| *(2026-11-19, [#1070](https://github.com/bricef/factor-q/issues/1070))* The fold of `invocation.operator_recovered` records the termination request beside the run's outcome, and writes no archive record; `completed`, `failed` and `invocation.archived` record who ended the run and when | A drop turned a finished run `failed` and wrote an empty archive record, which shadowed the worker's when the drop landed first, so a run's real final state could be lost and a dropped completed run's record disagreed with its row. Now a drop of a run that has ended changes nothing but the request; one of a run that has not ends it provisionally, and the run's own ending, or an archive saying `completed`, replaces that. Every time is the event's own: `terminal_at_ms` for an archive. A conflicting ending is logged at error wherever the row names its ender, so a `completed` reaching a run's own archived failure, which used to log at warn, is an error now; the warn is left only for a `failed`, archived row with no ender, as older drops left. Replayed, an old drop of a completed run reads `completed` with the request beside it. Behaviour, not shape: no field changes, so `schema_version` stays at 3. |
| *(2026-11-25, [#1108](https://github.com/bricef/factor-q/issues/1108))* A failure reproduced on resume publishes the failed call's own `llm.failure` again, before the run's `failed`, and that `failed` carries the run's totals | A billed agent turn that failed, with the daemon stopping before its `llm.failure` went out, left no event on the stream carrying the call's usage and cost, and the next start reproduced only a `failed` whose `partial_totals` were all zero: every cost report missed the call, and the run's ending said it cost nothing. The worker now keeps the `llm.failure` on the call's WAL row and publishes that very event again, same `event_id`, so a copy that had already gone out counts once, and the `failed` carries the totals the run's WAL rows record. A trail can now hold an `llm.failure` with no `llm.dispatched` before it (invariant 3). No field changes, so `schema_version` stays at 3. |
| *(2026-11-25, [#1168](https://github.com/bricef/factor-q/issues/1168))* A resume publishes a successful call's lost `llm.response` again, before the run goes on | A bus fault or a stop at a successful call's `llm.response` publish left the call's usage and cost on no event: the resume replayed the call's WAL row and the run went on without it, so every cost report missed the call and `fq invocation turns` missed its turn. The worker now keeps the `llm.response` on the call's WAL row until its publish returns, and a resume publishes that very event again, same `event_id`, so a copy that had already gone out counts once. The resumed run's events chain on from it. No field changes, so `schema_version` stays at 3. |
| *(2026-12-07, [#1167](https://github.com/bricef/factor-q/issues/1167))* A resume publishes a failed sampling or elicitation call's lost `llm.failure` again, before the run goes on | A bus fault or a stop at the `llm.failure` of a billed sampling or elicitation call left the call's usage and cost on no event. The call runs inside a tool call, so the run was left ambiguous, and the resume after an operator's `fq invocation resume` skipped the call's row: every cost report missed the call. The worker now keeps such a call's `llm.failure` on its WAL row until its publish returns, as it does a successful call's `llm.response`, and that resume publishes that very event again, same `event_id`, so a copy that had already gone out counts once. The resumed run's events chain on from it. No field changes, so `schema_version` stays at 3. |
| *(2026-12-07, [#1169](https://github.com/bricef/factor-q/issues/1169))* An operator's drop of a run whose rows the daemon holds in flight, and is not driving, publishes what those rows keep for a resume before it goes out; `invocation.operator_recovered` gains optional `totals` | A run whose drive ended at its last call's `llm.response` or `llm.failure` publish keeps that event on the call's WAL row for a resume, and a drop ended the run without publishing it, so the call's usage and cost reached no event and no cost report. The drop now publishes it first, the very event, same `event_id`, by the resume's own code, so a copy that had already gone out counts once; a publish that fails refuses the drop with nothing published. The drop's event carried no totals at all, and a drop publishes no `failed`, so a dropped run's ending said nothing of its spend; it now carries the totals the rows record, and leaves them out, never zero, when the dropping daemon cannot know them. Optional and omitted when absent, so `schema_version` stays at 3; a reader built before this ignores it, and a drop from before it reads as not known, which is what it was. The projection gives it no cost column. |
| *(2026-12-07, [#1017](https://github.com/bricef/factor-q/issues/1017))* `llm.response` gains optional `parts_withheld`, `{ size_bytes, limit_bytes }`: an `llm.response` the broker refuses for its size goes out without its parts, same `event_id`, carrying the call's usage and cost, before the run's `payload_too_large` `failed` | The refused event was the only one carrying the call's usage and cost. The run's `failed` held the cost in its totals, which no cost report reads, since a run's totals beside its calls' events would count every call twice, so `fq costs` missed a call that was made and paid for. Additive, so `schema_version` stays at 3, by the rule in [When the version moves](#when-the-version-moves): the field is absent on every response that went out whole, and every event already on the stream still reads. A reader built before this ignores the field and reads such a response as one with no parts. |
| *(2026-12-09, [#1199](https://github.com/bricef/factor-q/issues/1199))* The archive sweeper publishes what a dropped run's rows keep, an `llm.response` or `llm.failure`, before it hands the finished row off, and waits while the run is still driven | A live drop publishes nothing first, and its run finishes the step it is on after the drop: when that step's own publish failed, the event stayed on the call's row, and nothing published it, since no resume comes to a finished row. A drop another daemon handled publishes nothing first either, holding no rows. Either way the call's usage and cost reached no event and no cost report. The sweeper of the daemon holding the rows now publishes the very event, same `event_id`, by the resume's code, so a copy that had already gone out counts once; it comes after the drop and before the run's `invocation.archived`. No field changes, so `schema_version` stays at 3. |

## Changelog: v1 → v2

This was a breaking change with no wire-format compatibility shim. v1 events do not parse against v2 deserialisers and vice versa. Acceptable because no production deployment existed at the time of the change.

| Change | Reason |
|---|---|
| `schema_version` bumped 1 → 2 | Marks the wire-format break. |
| Top-level shape split: `{schema_version, event_id, timestamp, agent_id, invocation_id, event_type, payload}` → `{envelope, payload, annotations}` | Three structurally distinct layers express the trust/visibility boundary in the type system rather than by convention (ADR-0016, `inter-node-contracts-and-event-layers.md`). |
| Envelope gains `parent_event_id` | Reconstruct happens-before from the chain rather than timestamps. |
| Envelope gains `trace_id` | Reserved for multi-invocation graph traces; equal to `invocation_id` for now. |
| Envelope gains `schema_id` per payload variant | Versioned-from-day-one payload evolution. |
| Envelope gains optional `cost` | Cost is system-level accounting, not a typed contract between graph nodes (ADR-0016 §7). |
| `Cost` event type removed; `fq.agent.*.cost` subject removed | Cost folds into `envelope.cost` on `llm.response` events. |
| `Annotations` layer added (top-level `annotations` field, omitted when empty) | Substrate for advisory commentary; never read by consuming agents. The runtime enforces the consumer barrier via `Event::for_consumer_context`. |
| Well-known annotation keys: `notes`, `confidence`, `reasoning`, `sources_considered`, `flags` | Stable vocabulary for the learning loop; unknown keys still permitted. |
