//! The typed payload layer: what each event *says*, one struct per
//! `event_type`.
//!
//! The payload is the contract between graph nodes — the only layer
//! that drives downstream agent behaviour (see the [`events`](super)
//! module header for the three layers and their differing write
//! permissions). The variants that select between these shapes are
//! [`EventPayload`](super::EventPayload); the LLM-call cluster has its
//! own file, [`llm`](super::llm).
//!
//! Shapes only. Filling one in from what the runtime just did — a
//! reducer step, a WAL row, a worker's recovery scan — stays in
//! `fq-runtime` beside the state it reads.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::agent::{CapabilityValidation, ElicitationGrant, RootsGrant, SamplingGrant};
use crate::events::{EventKind, ToolCallId};
use crate::worker::WorkerId;

/// How a reducer state blob is written on the wire (base64 text) and
/// read (that, or the integer array earlier builds wrote): the serde
/// `with` module for [`InvocationArchivedPayload::final_state_blob`].
mod state_blob;

/// `invocation.ending_held`'s payload and the shapes it carries.
mod ending_held;
pub use ending_held::*;

/// The fixed sentinel every host-notice body is wrapped in
/// (`<host-notice>…</host-notice>`) — one marker for every producer,
/// forever (#88). It separates "runtime ambient info" from "principal
/// speaking" in the conversation, and the equivalence oracle strips
/// sentinel-prefixed user messages when comparing resumed traces
/// against uninterrupted references.
pub const HOST_NOTICE_SENTINEL: &str = "<host-notice>";

/// A durable host notice injected at a reducer step boundary (#155).
/// `body` is the producer-rendered text, sentinel included — the exact
/// string persisted in the WAL and replayed verbatim.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostNoticePayload {
    /// Producer discriminator (`resume` | `tools_changed` |
    /// `context_pressure`, …).
    pub kind: String,
    pub body: String,
}

/// Which moment of the invocation an [`EventPayload::InvocationSummary`](super::EventPayload::InvocationSummary)
/// describes. `Outcome` is terminal — the last summary an invocation
/// receives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SummaryKind {
    /// From the trigger payload: what work was expected.
    Start,
    /// Rolling update from the latest model turn: what it is doing now.
    Progress,
    /// Final line on `completed`/`failed`, naming the failure kind.
    Outcome,
}

/// A one-line operator-facing invocation summary (#216). The
/// summariser's token usage and cost ride `envelope.cost`
/// ([`CostMetadata`](super::CostMetadata)) exactly as they do for `llm_response` events, so
/// the payload carries only the line itself.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvocationSummaryPayload {
    pub kind: SummaryKind,
    /// The single summary line (bounded by `[summary].max_line_chars`).
    pub summary: String,
}

/// Published when an agent invocation begins.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TriggeredPayload {
    /// Which trigger this invocation answers (the runtime's `trigger`
    /// module owns the trigger itself).
    ///
    /// Optional in the *deserialised* form only: events on the log
    /// predate the identity, and a required field would break replay
    /// and older peers. Every event written since carries one.
    #[serde(default)]
    pub trigger_id: Option<Uuid>,
    pub trigger_source: TriggerSource,
    pub trigger_subject: Option<String>,
    pub trigger_payload: Value,
    pub config_snapshot: ConfigSnapshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TriggerSource {
    Manual,
    Subject,
    Schedule,
}

/// Snapshot of the agent's configuration at trigger time.
///
/// Captured on `triggered` so that replay is meaningful even if the agent
/// definition is later modified.
///
/// **A subset, not the definition.** `Agent` carries five fields this
/// does not — `max_iterations`, `effort`, `trigger`, `mcp_servers`,
/// `static_resources` — each of which changes what actually ran. See
/// `Agent::to_snapshot` and #512.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConfigSnapshot {
    pub name: String,
    pub model: String,
    pub system_prompt: String,
    pub tools: Vec<String>,
    pub sandbox: SandboxSnapshot,
    pub budget: Option<f64>,
    /// Per-agent output-token override, absent on older snapshots.
    #[serde(default)]
    pub max_tokens: Option<u32>,
    /// MCP capability grants (ADR-0017) captured for audit. Absent for
    /// snapshots written before Step 8 / for agents that grant nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling: Option<SamplingGrant>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roots: Option<RootsGrant>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elicitation: Option<ElicitationGrant>,
    /// Per-capability validation policy (redaction + evaluator gates),
    /// captured for audit. Default-empty for agents that configure none.
    #[serde(default, skip_serializing_if = "CapabilityValidation::is_empty")]
    pub sampling_validation: CapabilityValidation,
    #[serde(default, skip_serializing_if = "CapabilityValidation::is_empty")]
    pub elicitation_validation: CapabilityValidation,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SandboxSnapshot {
    #[serde(default)]
    pub fs_read: Vec<String>,
    #[serde(default)]
    pub fs_write: Vec<String>,
    #[serde(default)]
    pub network: Vec<String>,
    #[serde(default)]
    pub env: Vec<String>,
    #[serde(default)]
    pub exec_cwd: Vec<String>,
}

/// Published when the agent invokes a tool.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallPayload {
    /// The initiating turn's Round; 0 on pre-field events.
    #[serde(default)]
    pub round: u64,
    pub tool_call_id: ToolCallId,
    pub tool_name: String,
    pub parameters: Value,
}

/// WAL middle-state event for tool dispatch. Emitted between
/// [`ToolCallPayload`] and [`ToolResultPayload`] once the tool
/// has returned control to the runtime — before the result is
/// durably written.
///
/// Operationally informational: downstream consumers can ignore
/// it (existing consumers do). Recovery uses the matching
/// `tool_dispatch.status = 'dispatched'` row in the worker
/// store, not this event.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDispatchedPayload {
    pub tool_call_id: ToolCallId,
    pub tool_name: String,
}

/// Payload for [`EventPayload::InvocationAmbiguous`](super::EventPayload::InvocationAmbiguous). Carries
/// the minimum context an operator needs to make a recovery
/// decision: which kind of dispatch was stuck, and which
/// call_id it was on. The full context (parameters, request
/// payload, etc.) is in the worker's WAL and surfaced via
/// `fq invocation resume`/`drop` (step 9).
///
/// An automatic resume that could not be carried out — the
/// invocation left in flight, or its row unreadable — also rides
/// this event (#64) with the sentinel `stuck_entity: "recovery"`;
/// there is no stuck dispatch in that mode, so `stuck_call_id`
/// carries the invocation id and `note` carries the resume error.
/// A resume that returns an error after its run reached a
/// terminal event does not (#1005). Emission is guarded
/// once-per-invocation by the worker store's
/// `ambiguous_reported_at` stamp (see `mark_ambiguous_reported`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvocationAmbiguousPayload {
    /// Which entity in the WAL was stuck: `tool_dispatch` or
    /// `llm_dispatch`. Domain name, not a relational table
    /// reference (see WorkerStoreError::WalTransitionFailed).
    pub stuck_entity: String,
    /// The `tool_call_id` (for tools) or `request_id` (for LLM
    /// calls) of the stuck dispatch.
    pub stuck_call_id: String,
    /// Free-form note describing the operator-relevant context.
    pub note: String,
}

/// Payload for [`EventPayload::InvocationArchived`](super::EventPayload::InvocationArchived). Carries
/// the data the control-plane needs to populate
/// `invocation_archive`: emitting worker, terminal phase, final
/// state blob, and the timestamps the archive row's primary
/// index uses. `agent_id` and `invocation_id` live on the
/// envelope.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvocationArchivedPayload {
    /// Worker that owned the invocation. The control-plane uses
    /// this to address the ack back at
    /// `fq.worker.{worker_id}.invocation.archive_acked`.
    pub worker_id: WorkerId,
    /// Phase label as written into `invocation_state.phase` at
    /// terminal — `completed` or `failed`. Domain string, not a
    /// typed enum, because the phase vocabulary lives in the
    /// reducer harness, not the events layer.
    pub final_phase: String,
    /// Reducer state at the time of terminal. Opaque blob; the
    /// control-plane stores it as-is. On the wire it is padded
    /// standard base64 text, four bytes for every three of state;
    /// builds before #981 wrote a JSON array of integers, about four
    /// bytes for each one, and that form is still read (the
    /// `state_blob` module at the top of this file). The worker
    /// store's `InvocationStateRow::state_blob` and the archive
    /// table hold the bytes as a SQLite BLOB and never as JSON, so
    /// neither changed with it.
    #[serde(with = "state_blob")]
    pub final_state_blob: Vec<u8>,
    /// `invocation_state.started_at` (unix ms).
    pub started_at_ms: i64,
    /// `invocation_state.terminal_at` (unix ms).
    pub terminal_at_ms: i64,
}

/// Payload for [`EventPayload::InvocationArchiveAcked`](super::EventPayload::InvocationArchiveAcked). The
/// invocation id lives on the envelope; the payload carries
/// `worker_id` only because the subject token comes from there.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvocationArchiveAckedPayload {
    pub worker_id: WorkerId,
}

/// Payload for [`EventPayload::InvocationOperatorRecovered`](super::EventPayload::InvocationOperatorRecovered).
/// Operator-issued terminal transition for an invocation.
/// The `invocation_id` and `agent_id` live on the envelope.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvocationOperatorRecoveredPayload {
    /// Action the operator took. v1 is always `"drop"`; the
    /// field exists so future actions (`resume`, `requeue`)
    /// can be distinguished without minting a new variant.
    pub action: String,
    /// Phase the invocation should be marked at. v1 is
    /// always `"failed"`; a future `resume` would set
    /// `"completed"`.
    pub final_phase: String,
    /// Free-form reason supplied by the operator (e.g. via
    /// `--reason`). Audit-only; consumers must not parse it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Who asked for the drop: the principal of the edge token its
    /// request came in on (`admin` for the daemon's own token), a name
    /// and never the token. Absent: not recorded, as for a drop made with
    /// no edge caller, or published by a build before this field (issue
    /// 1070).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_by: Option<String>,
    /// Whether an archive of the run may follow the drop, as the daemon
    /// that published it knew (issue 1070). Absent: not recorded, as for
    /// a drop published by a build before this field, which a reader
    /// takes as [`DropArchive::Pending`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive: Option<DropArchive>,
    /// The run's totals as the publishing daemon's worker rows record
    /// them, by the rule a resume rebuilds them by (issue 1169): set when
    /// that daemon holds the run's rows in flight and is not driving it,
    /// so the drop is what ends a run that will not move again. Absent
    /// when it cannot know them: no row of the run is there, the run had
    /// already ended and its own ending carries them, or the daemon was
    /// driving it, and the run finishes the step it is on after the drop.
    /// Absent too on a drop published by a build before this field. Never
    /// zeros for "not known". A run-level copy: each call's cost went out
    /// on its own event, which is what cost reports sum.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub totals: Option<RecordedTotals>,
}

/// Whether an archive of a dropped run may follow its drop
/// ([`InvocationOperatorRecoveredPayload::archive`], issue 1070).
///
/// A value this build does not know decodes as `unknown` rather than
/// failing the whole event: a later build may add one, and the rest of the
/// drop still reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DropArchive {
    /// An archive may follow: the run has a row on the dropping daemon's
    /// worker, one is being written, or its archive is already on record.
    Pending,
    /// None will: the run has no row on the dropping daemon's worker, none
    /// will be written there, and no archive is on record. `none` on the
    /// wire.
    #[serde(rename = "none")]
    WillNotCome,
    /// A value this build does not know, written by a later one. Nothing
    /// writes it.
    #[serde(other)]
    Unknown,
}

/// Audit payload for `fq invocation resume`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvocationOperatorResumedPayload {
    pub completed_call_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Published when a tool invocation completes (success or failure).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolResultPayload {
    /// The Round this result belongs to — its initiating assistant
    /// turn's round. 0 on pre-field events.
    #[serde(default)]
    pub round: u64,
    /// The tool's name, restated so a result renders standalone
    /// (the full parameters still ride the earlier `tool.call`
    /// event; `parent_event_id` traces the chain). Empty on
    /// pre-field events.
    #[serde(default)]
    pub tool_name: String,
    pub tool_call_id: ToolCallId,
    pub output: String,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<ToolErrorKind>,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolErrorKind {
    SandboxViolation,
    InvalidParameters,
    ExecutionFailed,
    Timeout,
    PermissionDenied,
}

/// Agent-declared task outcome (#125). The serde spellings are the
/// wire contract and must stay in lockstep with fq-tools'
/// `TASK_STATUS_VALUES` (the `report_outcome` schema enum) — the
/// harness parses those strings into this type.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    #[default]
    Success,
    Failed,
    Blocked,
    Partial,
}

impl TaskStatus {
    /// Parse a wire spelling; `None` for anything unrecognised (the
    /// harness treats that as "not a valid declaration").
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "success" => Some(TaskStatus::Success),
            "failed" => Some(TaskStatus::Failed),
            "blocked" => Some(TaskStatus::Blocked),
            "partial" => Some(TaskStatus::Partial),
            _ => None,
        }
    }
}

/// Published when an invocation finishes successfully.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompletedPayload {
    /// The agent's own declaration of how the *task* went (#125) —
    /// orthogonal to the runtime axis (`FailedPayload`/`FailureKind`
    /// model runtime failure; this models "the runtime worked, and
    /// here is whether the goal was achieved"). Declared via the
    /// terminal `report_outcome` tool; an invocation that never
    /// declares defaults to `Success`, so pre-#125 events and
    /// undeclared runs read exactly as before.
    #[serde(default)]
    pub task_status: TaskStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_summary: Option<String>,
    pub total_llm_calls: u32,
    pub total_tool_calls: u32,
    pub total_cost: f64,
    pub total_duration_ms: u64,
}

/// Published when an invocation terminates with an error.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailedPayload {
    pub error_kind: FailureKind,
    pub error_message: String,
    pub phase: FailurePhase,
    pub partial_totals: InvocationTotals,
    /// The structured facts behind the failure, for the kinds that have
    /// any ([#952](https://github.com/bricef/factor-q/issues/952)): what
    /// `error_message` says in prose, as values a reader can use without
    /// parsing it. The message stays, for people. Absent from the wire
    /// when there is none, so a `failed` without one is exactly what it
    /// was before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<FailureDetail>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    BudgetExceeded,
    LlmError,
    /// The agent's `max_iterations` cap was reached before the model
    /// declared a final answer. Distinct from `RuntimeError`: hitting
    /// the cap is a configured limit doing its job, not a defect.
    MaxIterations,
    ToolError,
    SandboxViolation,
    RuntimeError,
    /// A transient pre-WAL trigger failure exhausted the consumer's
    /// delivery bound (#49) and was dead-lettered. Distinct from
    /// `RuntimeError` so operators can count and list dead letters
    /// (`fq doctor`, the dashboard) rather than losing them in the
    /// generic bucket.
    TriggerExhausted,
    /// An event of the run was larger than the broker accepts, so it
    /// could not be recorded and the run ended there
    /// ([#828](https://github.com/bricef/factor-q/issues/828));
    /// [`FailureDetail::PayloadTooLarge`] says which event, its size and
    /// the limit. Distinct from `RuntimeError` on both grounds the two
    /// kinds above give: the broker's `max_payload` refusing an event is
    /// a configured limit doing its job, not a defect, and a run started
    /// again on the same work is likely to reach the same limit, so a
    /// reader that retries by kind (the github-watcher) must be able to
    /// tell it apart.
    PayloadTooLarge,
}

/// The structured facts behind one failure, a variant per kind of fact
/// ([#952](https://github.com/bricef/factor-q/issues/952)). Typed
/// rather than a free-form map so that the compiler and the golden event
/// corpus pin every shape a reader depends on; the cost is that a new
/// kind of detail is a code change and a corpus exemplar.
///
/// Orthogonal to [`FailureKind`]: the kind is the bucket a failure is
/// counted in, the detail is what was measured when it happened. Tagged
/// by `kind`, like the schema's other payload enums
/// ([`LlmCallOrigin`](super::LlmCallOrigin), [`Message`](super::Message)).
// Adding a variant is additive for older readers too, which is what
// `Unknown` is for: a build that does not know a kind reads the detail
// as `Unknown` and keeps the rest of the `failed` event. Without it, a
// detail — an optional enrichment — would make the whole event
// unreadable: acked as poison by the durable consumers, fatal to every
// tail reader of the `failed` subject. Only an unknown *tag* degrades; a
// known kind with a malformed body is still refused, as an unknown
// `event_type` degrades and a malformed known payload does not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FailureDetail {
    /// An event was too large for the broker to accept: which event, its
    /// size on the wire (the JSON and the header sent with it, as the
    /// broker counts), and the `max_payload` it exceeded, both in bytes
    /// (see [#828](https://github.com/bricef/factor-q/issues/828)).
    PayloadTooLarge {
        /// The type of the event that could not be published, spelled as
        /// that event's own `event_type` on the wire.
        event_type: EventKind,
        size_bytes: u64,
        limit_bytes: u64,
    },
    /// A detail of a kind this build does not know — one a newer build
    /// added. It is what a reader holds in that case, and nothing ever
    /// writes it: the runtime never constructs it, and the body it
    /// stands for is discarded on the way in.
    #[serde(other)]
    Unknown,
}

/// Where a run was when it failed, on a `failed` event.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailurePhase {
    /// The run failed before its first write to the worker's WAL, so it
    /// has no start on record. Every other phase is published only for a
    /// run that made its first WAL write: its row is in flight, or the run
    /// itself has just finished it. A run whose row an operator's drop
    /// finished publishes no `failed` of its own, outside the one narrow
    /// window the event schema names. That holds for events from builds
    /// that read the phase from the WAL; an earlier build could publish
    /// another phase for a run with no row.
    Setup,
    Reducer,
    HostStepBudget,
    Budget,
    LlmRequest,
    LlmResponse,
    ToolCall,
    ToolResult,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct InvocationTotals {
    pub total_llm_calls: u32,
    pub total_tool_calls: u32,
    pub total_cost: f64,
    pub total_duration_ms: u64,
    /// Cumulative spend on server-initiated sampling within this
    /// invocation (a subset of `total_cost`), tracked separately so
    /// the sampling sub-budget can be enforced (ADR-0018). Defaults
    /// to 0 for totals written before sampling existed.
    #[serde(default)]
    pub sampling_cost: f64,
    /// Cumulative spend on server-initiated elicitation within this
    /// invocation (a subset of `total_cost`), tracked separately so
    /// the elicitation sub-budget can be enforced (ADR-0018).
    #[serde(default)]
    pub elicitation_cost: f64,
}

/// Published when the `fqd` daemon starts up.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemStartupPayload {
    /// Unique id for this daemon run. All system events from a
    /// single `fqd` invocation share this id.
    pub runtime_id: Uuid,
    /// Version of the fq binary (the value of `CARGO_PKG_VERSION`
    /// at build time).
    pub version: String,
    /// The broker URL the daemon connected to — host and port only.
    /// The credential is never part of it: `[nats] url` is refused at
    /// validation if it carries userinfo, and the token travels through
    /// `[nats] token_env` instead (#540). `event.get` serves this
    /// payload whole to any `read:event` holder, which is why the
    /// guarantee is structural rather than a redaction pass.
    pub nats_url: String,
    /// Number of agents loaded from the configured agents
    /// directory at startup.
    pub agents_loaded: u32,
    /// Number of pricing entries loaded.
    pub pricing_entries: u32,
    /// Which pricing table this run accepted: its source, the upstream
    /// commit it was read at, and the digest of the bytes accepted
    /// ([#735](https://github.com/bricef/factor-q/issues/735)). Every
    /// cost record this run writes cites the short version derived from
    /// it, so a spend figure is traceable to the prices that produced
    /// it.
    ///
    /// `None` where no table was accepted at all — no fetch, no cache —
    /// which is the empty-table case ADR-0004's startup guarantee
    /// refuses to run on anyway.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing_table: Option<crate::events::PricingProvenance>,
}

/// Published when the `fqd` daemon shuts down.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemShutdownPayload {
    pub runtime_id: Uuid,
    /// Short machine-readable reason, e.g. `"ctrl_c"`,
    /// `"task_failed"`, `"error"`.
    pub reason: String,
    /// True if the shutdown was requested gracefully (Ctrl-C,
    /// operator intervention), false if it was triggered by an
    /// unexpected task failure or error.
    pub clean: bool,
}

/// Published when one of the hosted tasks inside `fqd` (the
/// projection consumer, the trigger dispatcher, etc.) exits with
/// an error before a graceful shutdown was requested.
///
/// These events are the canary for "the daemon looks alive but a
/// piece of it silently stopped working". The runtime publishes
/// one per task failure and then shuts itself down so operators
/// don't unknowingly rely on a half-broken daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemTaskFailedPayload {
    pub runtime_id: Uuid,
    /// Symbolic name of the task that failed (e.g.
    /// `projection_consumer`, `trigger_dispatcher`).
    pub task_name: String,
    pub error_message: String,
}

/// Counts of in-flight invocations classified by recovery
/// category at daemon startup. Emitted once per `fqd`
/// after the worker recovery scan completes.
///
/// The same counts are surfaced live via `fq status`; this
/// event records the snapshot so historical recovery
/// behaviour is queryable through the existing event
/// projection (`fq events query --event-type=system_recovery`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemRecoveryPayload {
    pub runtime_id: Uuid,
    pub worker_id: String,
    /// Number of invocations classified as safe-resume
    /// (intent-only or no dispatches; can be auto-recovered
    /// by re-running from the persisted state).
    pub safe_resume: u32,
    /// Number of invocations classified as safe-replay
    /// (action completed; result fed to next reducer step).
    pub safe_replay: u32,
    /// Number of invocations classified as ambiguous
    /// (dispatched-without-completed; surfaced to operator
    /// rather than auto-recovered).
    pub ambiguous: u32,
    /// Total = safe_resume + safe_replay + ambiguous.
    pub total: u32,
}

/// Payload for [`EventPayload::WorkerHeartbeat`](super::EventPayload::WorkerHeartbeat). Identifies
/// which worker the heartbeat is for; the timestamp lives on
/// the envelope.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerHeartbeatPayload {
    pub worker_id: WorkerId,
    /// The newest step boundary across this worker's in-flight
    /// invocations, in unix ms — the largest `updated_at` in its WAL —
    /// or `None` when it holds no in-flight work.
    ///
    /// A beat says the *process* is alive. Without this field that is
    /// all it says, so a worker wedged inside one invocation goes on
    /// beating and never looks stale to anything (production-readiness
    /// review, finding F). With it, a reader can tell a busy worker from
    /// a stopped one without a second timestamp source: the beat is
    /// fresh and the step boundary is old.
    ///
    /// Worker-scoped rather than per-invocation on purpose. Which
    /// invocation is the offender is a question the WAL already answers
    /// row by row, and the sweep that asks it reads that WAL directly;
    /// putting a per-invocation list on a 10-second ping would put the
    /// same rows on the wire ~8,600 times a day to answer a question
    /// nothing asks of the beat.
    ///
    /// Optional on read, and always written: a beat recorded before
    /// this field existed deserialises with it absent, which reads as
    /// "not recorded" rather than as a boundary of zero.
    #[serde(default)]
    pub last_step_at_ms: Option<i64>,
}

/// Payload for [`EventPayload::WorkerOrphaned`](super::EventPayload::WorkerOrphaned).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerOrphanedPayload {
    pub worker_id: WorkerId,
    pub last_heartbeat_ms: i64,
}

/// Payload for [`EventPayload::InvocationStuck`](super::EventPayload::InvocationStuck):
/// an in-flight invocation that has not crossed a step boundary within
/// the runtime's stuck threshold. The invocation and its agent ride the
/// envelope; this carries what an operator needs to judge the report
/// without a second call — when it last moved, how long it was given,
/// and where it stopped.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvocationStuckPayload {
    /// The last step boundary: `invocation_state.updated_at`, in unix
    /// ms. Subtract it from the envelope timestamp for the stall's age.
    pub last_step_at_ms: i64,
    /// The threshold that was crossed, in ms. Carried on the event
    /// because it is *derived* from the daemon's timeouts rather than
    /// fixed, so a reader cannot recompute it and two daemons with
    /// different configuration legitimately disagree about the same
    /// stall.
    pub stuck_after_ms: i64,
    /// The reducer phase the invocation stopped in — `awaiting_model`,
    /// `awaiting_tool`, and so on.
    pub phase: String,
    /// How many reducer steps it had taken when it stopped.
    pub step_index: u32,
}

/// Why an invocation was put down. One reason today; an enum because a
/// deferral is a decision with a cause, and the cause is data a reader
/// switches on rather than a string it pattern-matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeferralReason {
    /// The model is rate-limited past what the retry layer waits in
    /// place (<https://github.com/bricef/factor-q/issues/278>).
    RateLimited,
}

/// Payload for [`EventPayload::InvocationDeferred`](super::EventPayload::InvocationDeferred):
/// the worker put an in-flight invocation down rather than fail it,
/// and will pick it up again. The invocation and its agent ride the
/// envelope; this carries what the reader needs to know about the
/// decision — why, on which model, and for how long.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvocationDeferredPayload {
    pub reason: DeferralReason,
    /// The model that was throttled — the throttle's key.
    pub model: String,
    /// How long the invocation is deferred for, in milliseconds: the
    /// largest of what the provider's `Retry-After` asked for, the
    /// model's escalating default pause, and the pause still in force.
    /// The provider's own number is on the `llm.failure` just before.
    pub retry_after_ms: u64,
}

/// One maintenance task run, as it ended (#257).
///
/// Emitted by the daemon's maintenance consumer for every message it
/// resolves off `fq.maintenance.>` — including the ones it refuses, so
/// a task name this build does not know is a record rather than a
/// dropped message. A *suppressed redelivery* emits nothing: one run
/// id produces exactly one of these, which is what makes "the task did
/// not run twice" observable from the event log alone.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaintenanceRunPayload {
    /// The task token exactly as it appeared on the subject. A
    /// `String` rather than the runtime's closed task enum because a
    /// refusal has, by definition, no enum value to name — and the
    /// operator looking at the refusal needs to see what was actually
    /// published.
    pub task: String,
    /// What made this run distinct from a redelivery of itself: the
    /// publisher's `Nats-Msg-Id` (fq-cron sets
    /// `fq-cron/<job>@<slot>`), or `seq:<stream sequence>` when the
    /// message carried no id.
    pub run_id: String,
    /// How it ended.
    pub outcome: MaintenanceOutcome,
    /// Wall time the task itself took. Zero on a refusal — nothing ran.
    pub duration_ms: u64,
}

/// The three ways a maintenance message resolves.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MaintenanceOutcome {
    /// The task ran and reported success. `detail` is the task's own
    /// one-line account of what it did, for the operator surface.
    Succeeded { detail: String },
    /// The task ran and failed. The run is over — the message is
    /// acked, not retried, because the schedule is the retry: a
    /// maintenance task redelivered inside its own cadence would stack
    /// up behind the next fire (fq-cron D5's "fires never queue").
    Failed { error: String },
    /// Nothing ran: the subject named no task this build has a
    /// registry entry for. A typed refusal, never a silent drop.
    ///
    /// Two shapes reach here, and only because the durable filters on
    /// `fq.maintenance.>`: a name with no variant (`fq.maintenance.
    /// compact-everything`), and a dotted tail, which is not a task
    /// name with a dot in it (`fq.maintenance.a.b`). A subject outside
    /// the prefix entirely cannot arrive — the refusal arm for it
    /// exists because the parse is fallible, not because the case is
    /// reachable.
    Refused { reason: String },
}

/// A log record a connected MCP server emitted (`notifications/message`),
/// forwarded to the event bus by the daemon's notification drain
/// (ADR-0020). Daemon-scoped: shared MCP servers are not tied to a
/// single agent or invocation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerLogPayload {
    /// The MCP server that emitted the record (its declared name).
    pub server: String,
    /// MCP log level name (`"debug"`..`"emergency"`).
    pub level: String,
    /// Optional logger / category tag from the server.
    pub logger: Option<String>,
    /// The structured log payload as the server sent it.
    pub data: serde_json::Value,
}
