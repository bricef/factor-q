//! Golden-master output tests for every DB-backed read command (#261).
//!
//! Each test seeds a deterministic store (fixed UUIDs, fixed
//! timestamps), starts a broker and a daemon over it, pairs a client
//! once, then drives the real binary via `CARGO_BIN_EXE_fq` and
//! compares stdout to a committed golden file under `tests/golden/`.
//!
//! These snapshots are the acceptance oracle for the Views read-path
//! refactor: a behavioural change in any read command's output is a
//! hard diff here, never a silent drift.
//!
//! **Every golden is daemon-backed now.** A per-process fixture store
//! with no daemon used to sit beside these, for the verbs that read a
//! store in the client; verb 14 flipped the last of them, and the
//! harness went with it.
//!
//! Volatile output is normalised before comparison and the two halves
//! are separate on purpose: wall-clock-derived numbers are collapsed
//! by [`redact`] on lines the caller marks, while a tempdir path or a
//! random port is replaced by the test that minted it — a value only
//! its own fixture knows. Everything else must be byte-identical.
//!
//! To regenerate after an intentional output change:
//! `UPDATE_GOLDEN=1 cargo test -p fq-daemon --test golden` — then review
//! the diff like any other code change.

use std::path::{Path, PathBuf};
use std::process::Command;

use fq_test_support::TestChild;
use std::time::Duration;

use fq_runtime::bus::TRIGGER_STREAM_NAME;
use fq_runtime::control_plane::ownership::RowState;
use fq_runtime::control_plane::store::{
    ArchiveState, ControlPlaneStore, EndedBy, InvocationArchiveRow, MoveFacts, OwnerStatus,
    TerminationRequest, TriggerKey, WorkerStatus,
};
use fq_runtime::events::{
    CostMetadata, Event, EventPayload, FailureKind, FailurePhase, InvocationTotals, LlmCallOrigin,
    Message, StopReason, TokenUsage, TriggerSource, TriggeredPayload,
};
use fq_runtime::llm::ChatResponse;
use fq_runtime::worker::InvocationStateRow;
use fq_runtime::{AgentId, ProjectionStore, WorkerStore};
use uuid::Uuid;

// ------------------------------------------------------------------
// Fixed identities. Everything the fixture writes is derived from
// these constants so rendered output is stable across runs and
// machines.
// ------------------------------------------------------------------

/// Fixture epoch: 2026-01-02 03:04:05 UTC, far enough in the past that
/// "is it stale/stuck?" classifications are stable, recent enough that
/// nothing overflows a duration formatter.
const BASE_MS: i64 = 1_767_323_045_000;

const INV_COMPLETED: &str = "1c000000-0000-7000-8000-000000000001";
const INV_FAILED: &str = "2f000000-0000-7000-8000-000000000002";
const INV_INFLIGHT: &str = "3a000000-0000-7000-8000-000000000003";
const INV_ARCHIVED: &str = "4e000000-0000-7000-8000-000000000004";
/// Named by a trigger claim and by nothing else: ids reserved by
/// deliveries that never started a run.
const INV_NEVER_STARTED: &str = "5d000000-0000-7000-8000-000000000005";
const INV_AWAITING: &str = "7a000000-0000-7000-8000-000000000007";
const INV_AGED_OUT: &str = "8b000000-0000-7000-8000-000000000008";
const INV_EARLIER_STREAM: &str = "9c000000-0000-7000-8000-000000000009";
/// A run that completed long before any drop of it, with no request on
/// record (issue 1070).
const INV_DONE: &str = "ad000000-0000-7000-8000-00000000000d";
/// A run an operator's drop ended, its reason the kind of free text a
/// human line must not print raw (issue 1070).
const INV_DROPPED: &str = "bd000000-0000-7000-8000-00000000000e";
/// The dropped run's reason: a newline that would forge a line, an escape
/// sequence, and more text than a line holds.
const DROPPED_REASON: &str = "stuck in a loop\n  status:   completed\u{1b}[2J and then some";

/// The creation time, in nanoseconds, of the incarnation of the trigger
/// stream the January runs' claims were made on: a minute before
/// [`BASE_MS`], and so earlier than the one the fixture's broker creates.
const SEEDED_STREAM_EPOCH: i64 = (BASE_MS - 60_000) * 1_000_000;

const AGENT_RESEARCHER: &str = "researcher";
const AGENT_FIXER: &str = "fixer";

/// The worker rows this fixture seeds `alive` with a 2026-01-02
/// heartbeat — a contradiction the daemon's stale sweep exists to
/// repair. It promotes each one to `stale`, publishing one
/// `worker.orphaned` apiece, and the fixture then freshens all three
/// back to `alive`, which is the state the roster golden pins.
///
/// One list with two readers, deliberately: the barrier that waits for
/// the sweep to finish and the freshening that follows it must name the
/// same rows, or the fixture waits for something it never restores (or
/// restores something it never waited for).
const SEEDED_ANCIENT_ALIVE: [&str; 3] = ["fixer", "researcher", "worker-beta"];

fn fixed_uuid(n: u32) -> Uuid {
    Uuid::parse_str(&format!("00000000-0000-7000-8000-0000000010{n:02}")).unwrap()
}

fn inv(id: &str) -> Uuid {
    Uuid::parse_str(id).unwrap()
}

// ------------------------------------------------------------------
// Fixture seeding
// ------------------------------------------------------------------

/// Stamp determinism onto a freshly built event: fixed event id and a
/// fixed envelope timestamp (`Event::new` uses wall-clock now).
fn stamp(mut event: Event, seq: u32, at_ms: i64) -> Event {
    event.envelope.event_id = fixed_uuid(seq);
    event.envelope.timestamp = chrono::DateTime::from_timestamp_millis(at_ms).unwrap();
    event
}

fn snapshot_for(agent: &str) -> fq_runtime::events::ConfigSnapshot {
    fq_runtime::Agent::builder()
        .id(agent)
        .model("claude-haiku")
        .system_prompt("You are a deterministic fixture.")
        .build()
        .unwrap()
        .to_snapshot()
}

/// An operator's drop of `invocation`, made by `on-call` at `at_ms`, as
/// the command publishes it, saying `archive` of the run's archive.
fn dropped(
    agent: &str,
    invocation: &str,
    (seq, at_ms): (u32, i64),
    reason: &str,
    archive: fq_runtime::events::DropArchive,
) -> Event {
    stamp(
        Event::new(
            AgentId::new(agent).unwrap(),
            inv(invocation),
            EventPayload::InvocationOperatorRecovered(
                fq_runtime::events::InvocationOperatorRecoveredPayload {
                    action: "drop".into(),
                    final_phase: "failed".into(),
                    reason: Some(reason.into()),
                    requested_by: Some("on-call".into()),
                    archive: Some(archive),
                    totals: None,
                },
            ),
        ),
        seq,
        at_ms,
    )
}

/// What a private edge fixture seeds beyond the shared fixture.
enum Extra {
    Nothing,
    /// [`seed_later_events`] of an invocation, so many.
    LaterEvents(&'static str, u32),
    /// An invocation's ownership row with a status this build cannot read.
    UnreadableRow(&'static str),
}

/// 2100-01-01T00:00:00Z: later than anything a test does.
const LATER_MS: i64 = 4_102_444_800_000;

/// `count` model responses of `invocation`, one a second from
/// [`LATER_MS`], in the projection.
async fn seed_later_events(dir: &Path, invocation: &str, count: u32) {
    let paths = fq_runtime::db::RuntimeDbPaths::under(dir);
    let proj = ProjectionStore::open(&paths.projection)
        .await
        .expect("open projection");
    for n in 0..count {
        let event = llm_response(
            AGENT_FIXER,
            invocation,
            60 + n,
            LATER_MS + i64::from(n) * 1_000,
            0.0,
            None,
        );
        proj.insert_event(&event, None).await.expect("insert event");
    }
}

fn triggered(agent: &str, invocation: &str, seq: u32, at_ms: i64) -> Event {
    let payload = EventPayload::Triggered(TriggeredPayload {
        trigger_id: None,
        trigger_source: TriggerSource::Manual,
        trigger_subject: None,
        trigger_payload: serde_json::Value::String("golden fixture trigger".into()),
        config_snapshot: snapshot_for(agent),
    });
    stamp(
        Event::new(AgentId::new(agent).unwrap(), inv(invocation), payload),
        seq,
        at_ms,
    )
}

/// The invocation's opening messages: the agent's system prompt and
/// the user message its trigger became. One definition seeded into
/// both records of that one fact — the WAL's first
/// `llm_dispatch.request_payload` (which the read service's transcript
/// mines) and the `llm.request` event (which the Turn fold folds into
/// the opening prompt turn). If the two ever disagree the fixture is
/// lying, not the code.
fn opening_messages() -> Vec<Message> {
    vec![
        Message::system("You are a deterministic fixture."),
        Message::user("Summarise the fixture, then read a file."),
    ]
}

/// `reasoning_tokens` is the provider's thought-versus-spoken split as
/// reported: `None` where the provider reports none, which is every
/// Anthropic call, and `Some(n)` where it does (#536).
fn cost(call: u32, total: f64, cumulative: f64, reasoning_tokens: Option<u32>) -> CostMetadata {
    CostMetadata {
        call_id: fixed_uuid(call),
        model: "claude-haiku".into(),
        input_tokens: 1_200,
        output_tokens: 340,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        input_cost: total * 0.7,
        output_cost: total * 0.3,
        total_cost: total,
        cumulative_invocation_cost: cumulative,
        cumulative_agent_cost: cumulative,
        origin: LlmCallOrigin::AgentTurn,
        reasoning_tokens,
        reported_cost: None,
        pricing_table: None,
    }
}

/// `fixer`'s response reports a split, as a model on an OpenAI-compatible
/// route does; `researcher`'s does not, as Anthropic's never do. So the
/// goldens pin both renderings — `n/a` beside a number — and the fold of
/// an unreported split with a reported one across `fixer`'s two calls.
fn llm_response(
    agent: &str,
    invocation: &str,
    seq: u32,
    at_ms: i64,
    total_cost: f64,
    reasoning_tokens: Option<u32>,
) -> Event {
    let payload = EventPayload::LlmResponse(fq_runtime::events::LlmResponsePayload {
        parts: fq_runtime::events::assistant_parts(
            Some("Fixture assistant reply.".into()),
            Vec::new(),
        ),
        round: 0,
        call_id: fixed_uuid(seq),
        stop_reason: StopReason::EndTurn,
        usage: TokenUsage {
            input_tokens: 1_200,
            output_tokens: 340,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens,
            cache_write_5m_tokens: None,
            cache_write_1h_tokens: None,
        },
        origin: LlmCallOrigin::AgentTurn,
        parts_withheld: None,
    });
    stamp(
        Event::new(AgentId::new(agent).unwrap(), inv(invocation), payload),
        seq,
        at_ms,
    )
    .with_cost(cost(seq, total_cost, total_cost, reasoning_tokens))
}

/// A call that ended in `llm.failure` (#447), in the shape that
/// bills: a 200 with nothing in it, so the provider's usage is
/// recoverable and priced onto the envelope exactly like a response.
/// The fixture carries one so the read commands are pinned against a
/// *failing* call, not only a succeeding one — the coverage whose
/// absence let the missing event ship.
fn llm_failure(agent: &str, invocation: &str, seq: u32, at_ms: i64, total_cost: f64) -> Event {
    let payload = EventPayload::LlmFailure(fq_runtime::events::LlmFailurePayload {
        round: 2,
        call_id: fixed_uuid(seq),
        model: "claude-haiku".into(),
        error_kind: fq_runtime::events::LlmErrorKind::EmptyResponse,
        error_message: "model returned an empty response (no content, no tool calls)".into(),
        duration_ms: 900,
        usage: Some(TokenUsage {
            input_tokens: 1_200,
            output_tokens: 340,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cache_write_5m_tokens: None,
            cache_write_1h_tokens: None,
            reasoning_tokens: None,
        }),
        origin: LlmCallOrigin::AgentTurn,
        error_message_withheld: None,
    });
    stamp(
        Event::new(AgentId::new(agent).unwrap(), inv(invocation), payload),
        seq,
        at_ms,
    )
    .with_cost(cost(seq, total_cost, total_cost, None))
}

/// The summariser's own call (#216): published under the reserved
/// `summary` agent id, bound by `invocation_id` to the invocation it
/// describes, costed on the envelope exactly like a response, and run
/// on a cheaper model than the agents.
///
/// The fixture carries one so `fq costs` is pinned against the
/// allocation rule (#466) rather than against a fleet that never pays
/// for its own framework: this spend belongs in every aggregate the
/// report shows and against no invocation in it.
fn invocation_summary(invocation: &str, seq: u32, at_ms: i64, total_cost: f64) -> Event {
    let payload = EventPayload::InvocationSummary(fq_runtime::events::InvocationSummaryPayload {
        kind: fq_runtime::events::SummaryKind::Outcome,
        summary: "Fixture run finished clean.".into(),
    });
    stamp(
        Event::new(AgentId::summary(), inv(invocation), payload),
        seq,
        at_ms,
    )
    .with_cost(CostMetadata {
        call_id: fixed_uuid(seq),
        model: "cheap-model".into(),
        input_tokens: 400,
        output_tokens: 20,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        input_cost: total_cost * 0.8,
        output_cost: total_cost * 0.2,
        total_cost,
        cumulative_invocation_cost: total_cost,
        cumulative_agent_cost: total_cost,
        origin: LlmCallOrigin::AgentTurn,
        reasoning_tokens: None,
        reported_cost: None,
        pricing_table: None,
    })
}

fn state_row(
    invocation: &str,
    agent: &str,
    phase: &str,
    started_at: i64,
    terminal_at: Option<i64>,
) -> InvocationStateRow {
    InvocationStateRow {
        invocation_id: invocation.to_string(),
        agent_id: agent.to_string(),
        schema_version: 1,
        phase: phase.to_string(),
        state_blob: b"{}".to_vec(),
        step_index: 2,
        started_at,
        updated_at: terminal_at.unwrap_or(started_at + 1_000),
        terminal_at,
        workspace_ref: None,
        archive_status: None,
        archive_published_at: None,
        trigger_source: Some("manual".into()),
        trigger_subject: None,
        trigger_payload: Some("\"golden fixture trigger\"".into()),
        terminal_outcome: None,
        terminal_published_at: None,
    }
}

async fn seed_at(dir: &Path, base_ms: i64) {
    let paths = fq_runtime::db::RuntimeDbPaths::under(dir);
    let proj = ProjectionStore::open(&paths.projection)
        .await
        .expect("open projection");

    // Projection events: two invocations for `researcher`, two for
    // `fixer`, with per-call costs on the LLM responses.
    for event in [
        triggered(AGENT_RESEARCHER, INV_COMPLETED, 1, base_ms),
        llm_response(
            AGENT_RESEARCHER,
            INV_COMPLETED,
            2,
            base_ms + 1_000,
            0.0125,
            None,
        ),
        stamp(
            Event::new(
                AgentId::new(AGENT_RESEARCHER).unwrap(),
                inv(INV_COMPLETED),
                EventPayload::Completed(fq_runtime::events::CompletedPayload {
                    task_status: Default::default(),
                    result_summary: Some("Fixture complete.".into()),
                    total_llm_calls: 2,
                    total_tool_calls: 1,
                    total_cost: 0.0125,
                    total_duration_ms: 5_000,
                }),
            ),
            3,
            base_ms + 5_000,
        ),
        triggered(AGENT_FIXER, INV_FAILED, 4, base_ms + 10_000),
        llm_response(
            AGENT_FIXER,
            INV_FAILED,
            5,
            base_ms + 11_000,
            0.0031,
            Some(40),
        ),
        llm_failure(AGENT_FIXER, INV_FAILED, 9, base_ms + 11_500, 0.0007),
        stamp(
            Event::new(
                AgentId::new(AGENT_FIXER).unwrap(),
                inv(INV_FAILED),
                EventPayload::Failed(fq_runtime::events::FailedPayload {
                    error_kind: FailureKind::ToolError,
                    error_message: "fixture tool exploded".into(),
                    phase: FailurePhase::ToolResult,
                    partial_totals: InvocationTotals {
                        total_llm_calls: 1,
                        total_tool_calls: 1,
                        total_cost: 0.0031,
                        total_duration_ms: 2_000,
                        ..Default::default()
                    },
                    detail: None,
                }),
            ),
            6,
            base_ms + 12_000,
        ),
        invocation_summary(INV_COMPLETED, 10, base_ms + 6_000, 0.000_9),
        triggered(AGENT_RESEARCHER, INV_INFLIGHT, 7, base_ms + 20_000),
        triggered(AGENT_FIXER, INV_ARCHIVED, 8, base_ms + 30_000),
        // The request on the completed run's row is a drop's, so its drop
        // event is on the stream too, made while the run ran (issue 1070).
        dropped(
            AGENT_RESEARCHER,
            INV_COMPLETED,
            (41, base_ms + 3_000),
            "golden fixture request",
            fq_runtime::events::DropArchive::Pending,
        ),
        triggered(AGENT_FIXER, INV_DONE, 42, base_ms + 40_000),
        stamp(
            Event::new(
                AgentId::new(AGENT_FIXER).unwrap(),
                inv(INV_DONE),
                EventPayload::Completed(fq_runtime::events::CompletedPayload {
                    task_status: Default::default(),
                    result_summary: Some("Done long ago.".into()),
                    total_llm_calls: 0,
                    total_tool_calls: 0,
                    total_cost: 0.0,
                    total_duration_ms: 2_000,
                }),
            ),
            43,
            base_ms + 42_000,
        ),
        triggered(AGENT_FIXER, INV_DROPPED, 44, base_ms + 50_000),
        // The run had no row on its worker: the drop said none will come,
        // as its row reads.
        dropped(
            AGENT_FIXER,
            INV_DROPPED,
            (45, base_ms + 51_000),
            DROPPED_REASON,
            fq_runtime::events::DropArchive::WillNotCome,
        ),
    ] {
        proj.insert_event(&event, None).await.expect("insert event");
    }

    // Worker WAL: a full llm+tool transcript for INV_COMPLETED, an open
    // (dispatched, uncompleted) LLM call for INV_INFLIGHT, and terminal
    // state for INV_FAILED.
    let worker = WorkerStore::open(&paths.worker)
        .await
        .expect("open worker store");
    worker
        .upsert_invocation_state(&state_row(
            INV_COMPLETED,
            AGENT_RESEARCHER,
            "completed",
            base_ms,
            Some(base_ms + 5_000),
        ))
        .await
        .unwrap();
    worker
        .upsert_invocation_state(&state_row(
            INV_FAILED,
            AGENT_FIXER,
            "failed",
            base_ms + 10_000,
            Some(base_ms + 12_000),
        ))
        .await
        .unwrap();
    worker
        .upsert_invocation_state(&state_row(
            INV_INFLIGHT,
            AGENT_RESEARCHER,
            "awaiting_model",
            base_ms + 20_000,
            None,
        ))
        .await
        .unwrap();

    let request_payload = serde_json::json!({ "messages": opening_messages() }).to_string();
    let first_response = serde_json::to_string(&ChatResponse {
        parts: fq_runtime::events::assistant_parts(
            Some("Reading the fixture file first.".into()),
            vec![fq_runtime::events::MessageToolCall {
                tool_call_id: fq_runtime::events::ToolCallId::new("tc-1").unwrap(),
                tool_name: "read_file".into(),
                parameters: serde_json::json!({"path": "fixture.txt"}),
            }],
        ),
        stop_reason: StopReason::ToolUse,
        usage: TokenUsage {
            input_tokens: 1_200,
            output_tokens: 340,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cache_write_5m_tokens: None,
            cache_write_1h_tokens: None,
            reasoning_tokens: None,
        },
        reported_cost_usd: None,
    })
    .unwrap();
    let second_response = serde_json::to_string(&ChatResponse {
        parts: fq_runtime::events::assistant_parts(
            Some("The fixture file says: deterministic.".into()),
            Vec::new(),
        ),
        stop_reason: StopReason::EndTurn,
        usage: TokenUsage {
            input_tokens: 1_400,
            output_tokens: 120,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cache_write_5m_tokens: None,
            cache_write_1h_tokens: None,
            reasoning_tokens: None,
        },
        reported_cost_usd: None,
    })
    .unwrap();

    worker
        .write_llm_intent(
            INV_COMPLETED,
            "req-1",
            "claude-haiku",
            &request_payload,
            &fq_runtime::events::LlmCallOrigin::AgentTurn,
            base_ms,
        )
        .await
        .unwrap();
    worker
        .write_llm_dispatched(INV_COMPLETED, "req-1", base_ms + 100)
        .await
        .unwrap();
    worker
        .write_llm_completed(
            INV_COMPLETED,
            "req-1",
            &first_response,
            false,
            0.0125,
            base_ms + 1_000,
        )
        .await
        .unwrap();
    worker
        .write_tool_intent(
            INV_COMPLETED,
            "tc-1",
            "read_file",
            "{\"path\":\"fixture.txt\"}",
            base_ms + 1_500,
        )
        .await
        .unwrap();
    worker
        .write_tool_dispatched(INV_COMPLETED, "tc-1", base_ms + 1_600)
        .await
        .unwrap();
    worker
        .write_tool_completed(
            INV_COMPLETED,
            "tc-1",
            "{\"bytes\":42,\"content\":\"deterministic\"}",
            false,
            base_ms + 2_000,
        )
        .await
        .unwrap();
    worker
        .write_llm_intent(
            INV_COMPLETED,
            "req-2",
            "claude-haiku",
            &request_payload,
            &fq_runtime::events::LlmCallOrigin::AgentTurn,
            base_ms + 3_000,
        )
        .await
        .unwrap();
    worker
        .write_llm_dispatched(INV_COMPLETED, "req-2", base_ms + 3_100)
        .await
        .unwrap();
    worker
        .write_llm_completed(
            INV_COMPLETED,
            "req-2",
            &second_response,
            false,
            0.0125,
            base_ms + 4_000,
        )
        .await
        .unwrap();

    // The in-flight invocation has an open dispatch (intent+dispatched,
    // never completed).
    worker
        .write_llm_intent(
            INV_INFLIGHT,
            "req-open",
            "claude-haiku",
            &request_payload,
            &fq_runtime::events::LlmCallOrigin::AgentTurn,
            base_ms + 21_000,
        )
        .await
        .unwrap();
    worker
        .write_llm_dispatched(INV_INFLIGHT, "req-open", base_ms + 21_100)
        .await
        .unwrap();

    // Control plane: workers in each lifecycle state, ownership rows,
    // and one archived invocation with no surviving worker state.
    let cp = ControlPlaneStore::open(&paths.control_plane)
        .await
        .expect("open control plane");
    cp.register_worker("worker-alpha", "golden-host", base_ms)
        .await
        .unwrap();
    cp.register_worker("worker-beta", "golden-host", base_ms + 1_000)
        .await
        .unwrap();
    cp.register_worker("worker-omega", "golden-host", base_ms + 2_000)
        .await
        .unwrap();
    assert!(cp.mark_worker_stale("worker-alpha").await.unwrap());
    cp.mark_worker_shutdown("worker-omega").await.unwrap();

    // The ownership rows as the coordination consumer leaves them: the two
    // finished runs with no archive record read their archive pending (a
    // run's ending moves its row before its archive arrives); the one
    // whose archive is seeded below reads archived. The two the run ended
    // record it as their ender at their ending's time (the completed one's
    // `completed` event's), and the completed one an operator's request
    // made while it ran, two seconds before it ended. The archived one is a row from before the termination record:
    // it names no ender and no request.
    let request = TerminationRequest {
        requested_at: base_ms + 3_000,
        requested_by: Some("on-call".to_string()),
        reason: Some("golden fixture request".to_string()),
    };
    let dropped_request = TerminationRequest {
        requested_at: base_ms + 51_000,
        requested_by: Some("on-call".to_string()),
        reason: Some(DROPPED_REASON.to_string()),
    };
    for (invocation, agent, status, archive, at, ended_at, asked) in [
        (
            INV_COMPLETED,
            AGENT_RESEARCHER,
            OwnerStatus::Completed,
            ArchiveState::Pending,
            base_ms + 5_000,
            Some(base_ms + 5_000),
            Some(&request),
        ),
        (
            INV_FAILED,
            AGENT_FIXER,
            OwnerStatus::Failed,
            ArchiveState::Pending,
            base_ms + 12_000,
            Some(base_ms + 12_000),
            None,
        ),
        (
            INV_INFLIGHT,
            AGENT_RESEARCHER,
            OwnerStatus::InFlight,
            ArchiveState::NotDue,
            base_ms + 20_000,
            None,
            None,
        ),
        (
            INV_ARCHIVED,
            AGENT_FIXER,
            OwnerStatus::Completed,
            ArchiveState::Archived,
            base_ms + 31_000,
            None,
            None,
        ),
        (
            INV_DONE,
            AGENT_FIXER,
            OwnerStatus::Completed,
            ArchiveState::Pending,
            base_ms + 42_000,
            Some(base_ms + 42_000),
            None,
        ),
        // Ended by the drop, which said none will come: the run had no
        // row on its worker.
        (
            INV_DROPPED,
            AGENT_FIXER,
            OwnerStatus::Failed,
            ArchiveState::WillNotCome,
            base_ms + 51_000,
            Some(base_ms + 51_000),
            Some(&dropped_request),
        ),
    ] {
        assert!(
            cp.compare_and_set_ownership(
                invocation,
                None,
                RowState {
                    status,
                    archive,
                    ended_by: ended_at.map(|_| {
                        if invocation == INV_DROPPED {
                            EndedBy::Drop
                        } else {
                            EndedBy::Run
                        }
                    }),
                    requested: asked.is_some(),
                },
                MoveFacts {
                    worker_id: Some(agent),
                    assigned_at: Some(at),
                    ended_at,
                    request: asked,
                },
            )
            .await
            .unwrap()
        );
    }

    cp.insert_archive(&InvocationArchiveRow {
        invocation_id: INV_ARCHIVED.to_string(),
        agent_id: AGENT_FIXER.to_string(),
        final_phase: "completed".to_string(),
        final_state_blob: b"{}".to_vec(),
        started_at: base_ms + 30_000,
        terminal_at: base_ms + 31_000,
        archived_at: base_ms + 31_500,
    })
    .await
    .unwrap();

    // The dispatcher's claims on the trigger deliveries the seeded runs
    // came from (#954), each by `worker-alpha` — the seeded stale worker,
    // so a process that has exited by the time the fixture's daemon reads
    // them. They are dated with the runs, in January, on an incarnation of
    // the stream from before the fixture's broker recreated it (a restart
    // keeps the incarnation; only recreating the stream changes it), so
    // the live dispatcher never meets them.
    //
    // INV_COMPLETED's claim is marked started, as every trigger-started
    // run's is: `invocation show` names it. INV_FAILED's never was though
    // the run reached a terminal row, and INV_NEVER_STARTED names a run
    // nothing records; `doctor` lists neither, and that is the assertion.
    // A started run's claim on a message that is gone can change nothing,
    // and a dead claim older than the claim retention window has aged out
    // of the report, the age at which the daemon's retention sweep would
    // delete it. That sweep's first tick is an hour after the daemon
    // starts, so it never runs inside a golden and these rows are still
    // there when the goldens read them.
    let key = |stream_seq| TriggerKey {
        stream: TRIGGER_STREAM_NAME,
        stream_epoch: SEEDED_STREAM_EPOCH,
        stream_seq,
    };
    for (seq, invocation, at) in [
        (1, INV_COMPLETED, base_ms - 1_000),
        (2, INV_FAILED, base_ms + 9_000),
        (5, INV_NEVER_STARTED, base_ms + 40_000),
    ] {
        cp.claim_trigger(key(seq), "worker-alpha", invocation, at)
            .await
            .unwrap();
    }
    cp.mark_trigger_started(key(1), INV_COMPLETED)
        .await
        .unwrap();
}

/// Claims left by `worker-alpha` hours or days before the golden runs —
/// the only ages at which `doctor` reports a dead claim, so they cannot be
/// dated with the January runs. Each names an invocation id it reserved
/// and nothing records, which is what a delivery that never started a
/// run leaves. Returns each wall-clock-derived value, with the name the
/// goldens show in its place.
///
/// - seq 1003, on the fixture broker's own stream, claimed two days ago:
///   its message is older than the stream keeps, so it never started and
///   will not be redelivered.
/// - seq 7, on the earlier incarnation, claimed three hours ago: its
///   message went with that stream.
/// - seq 1002, on the fixture broker's own stream, claimed an hour ago:
///   still deliverable, and the daemon has only just started, so it is
///   awaiting its redelivery. The sequences sit far above anything the
///   fixture publishes, so no delivery of the live stream meets them.
async fn seed_recent_claims(dir: &Path, stream_epoch: i64) -> Vec<(String, String)> {
    let cp = ControlPlaneStore::open(&fq_runtime::db::RuntimeDbPaths::under(dir).control_plane)
        .await
        .expect("open control plane");
    let now_s = chrono::Utc::now().timestamp();
    let mut named = vec![(stream_epoch.to_string(), "<STREAM_EPOCH>".to_string())];
    for (seq, epoch, invocation, age_s, name) in [
        (1003, stream_epoch, INV_AGED_OUT, 2 * 86_400, "AGED_OUT"),
        (
            7,
            SEEDED_STREAM_EPOCH,
            INV_EARLIER_STREAM,
            3 * 3_600,
            "EARLIER_STREAM",
        ),
        (1002, stream_epoch, INV_AWAITING, 3_600, "AWAITING"),
    ] {
        let claimed_at_ms = (now_s - age_s) * 1_000;
        let key = TriggerKey {
            stream: TRIGGER_STREAM_NAME,
            stream_epoch: epoch,
            stream_seq: seq,
        };
        cp.claim_trigger(key, "worker-alpha", invocation, claimed_at_ms)
            .await
            .unwrap();
        let rendered = chrono::DateTime::from_timestamp_millis(claimed_at_ms)
            .unwrap()
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        named.push((rendered, format!("<CLAIMED_{name}>")));
        named.push((claimed_at_ms.to_string(), format!("<CLAIMED_{name}_MS>")));
    }
    named
}

// ------------------------------------------------------------------
// Harness
// ------------------------------------------------------------------

// The store-backed fixture that used to live here — a seeded tempdir,
// a `Nats::Live | Nats::Closed` broker choice, and a `run_fq` that
// pointed the binary at both — is gone with verb 14.
//
// It existed for one reason: a CLI verb that read a store for itself
// needed a store to read and a broker to probe, and no daemon. `fq
// status` was the last such verb, so the harness outlived its subject
// by exactly one flip. Every golden below now runs the real binary
// against a real daemon over the authenticated edge, which is the only
// way any of these verbs works.
//
// `seed_at` stays: `EdgeFixture` seeds its own private copy from it.

/// Collapse every maximal ASCII-digit run in `line` to a single `#`.
fn collapse_digits(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_run = false;
    for c in line.chars() {
        if c.is_ascii_digit() {
            if !in_run {
                out.push('#');
                in_run = true;
            }
        } else {
            in_run = false;
            out.push(c);
        }
    }
    out
}

/// Normalise environment-dependent output so goldens are stable: on
/// lines containing any of `volatile_markers`, collapse
/// wall-clock-derived numbers.
///
/// Paths are not handled here. They belong to whichever fixture minted
/// them, so the two goldens that render one (`agent list`'s
/// definitions, `status`'s store paths) redact their own — the caller
/// knows which tempdir it made.
fn redact(raw: &str, volatile_markers: &[&str]) -> String {
    raw.lines()
        .map(|line| {
            if volatile_markers.iter().any(|m| line.contains(m)) {
                collapse_digits(line)
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

fn golden_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(format!("{name}.golden"))
}

fn compare_golden(name: &str, actual: &str) {
    let path = golden_path(name);
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, actual).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path).unwrap_or_else(|_| {
        panic!(
            "missing golden {path:?} — run `UPDATE_GOLDEN=1 cargo test -p fq-daemon --test golden` \
             and commit the result"
        )
    });
    if actual != expected {
        let diff: Vec<String> = expected
            .lines()
            .zip(actual.lines())
            .enumerate()
            .filter(|(_, (e, a))| e != a)
            .map(|(i, (e, a))| format!("line {}:\n  expected: {e}\n  actual:   {a}", i + 1))
            .collect();
        panic!(
            "golden mismatch for {name} ({} vs {} lines){}\n{}\n\nIf the change is intentional: \
             UPDATE_GOLDEN=1 cargo test -p fq-daemon --test golden, then review the diff.",
            expected.lines().count(),
            actual.lines().count(),
            if diff.is_empty() {
                " — line count only"
            } else {
                ":"
            },
            diff.join("\n")
        );
    }
}

// ------------------------------------------------------------------
// The snapshots: every DB-backed read command, human + JSON.
// ------------------------------------------------------------------

// A leftover v1 single-file layout used to be pinned here, as a
// migration hint a read command printed instead of opening (or worse,
// recreating) the legacy file. `fq costs` carried that test because it
// was the last read that still opened a store; cohort 4.4 flipped it,
// which took the last caller of `open_views` and the hint itself.
//
// The property survives its test, structurally and more strongly: a
// client read cannot meet a legacy layout because it opens nothing at
// all. That is asserted by `store_open_gate.rs` (no unmarked store
// opens outside the daemon) and `edge_migration_gate.rs` (no
// `open_views`, count zero). The split migration itself is the
// daemon's, and `fq_runtime::db`'s own tests pin it.

/// The flipped verbs' unpaired error is operator guidance, not a
/// stack trace: no stored connection means "run fq connect", stated.
/// Every newly flipped verb joins this list — `agent list` (verb 9) is
/// the one whose old self needed no daemon at all, cohort 4.3 adds the
/// three that used to need only a broker, and cohort 4.4 the two
/// reports, which needed neither.
///
/// `status` (verb 14) joins on the same terms and answers
/// differently: it still prints its local half on stdout, because a
/// client that was never paired is one nobody has set up rather than a
/// system with nothing to say. What this pins is that the reason
/// reaches stderr with the remedy in it — an operator who has not run
/// `fq connect` must be told that, not left to read "no daemon
/// answered" as an outage.
#[test]
fn flipped_verb_without_a_pairing_says_how_to_pair() {
    for verb in [
        &["invocation", "list"][..],
        &["agent", "list"],
        &["events", "tail"],
        &["dead-letters", "list"],
        &["reload"],
        &["down"],
        &["trigger", "researcher"],
        &["costs"],
        &["doctor"],
        &["status"],
    ] {
        let xdg = tempfile::tempdir().expect("xdg dir");
        let out = Command::new(fq_client_binary())
            .args(verb)
            .env("FQ_CLI_CONFIG", "/nonexistent/fq.toml")
            .env("XDG_CONFIG_HOME", xdg.path())
            .env("RUST_LOG", "off")
            .output()
            .expect("run fq binary");
        assert_ne!(out.status.code(), Some(0), "{verb:?} must fail unpaired");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("fq connect"),
            "unpaired {verb:?} must point at `fq connect`; got:\n{stderr}"
        );
    }
}

// REVIEWED GOLDEN CHANGE (plan Phase 4, verb 14) — the fourth in this
// migration, and the only one where what the golden pins is a
// different *scenario* rather than a corrected world.
//
// `fq status` reports on a daemon now, so the two obvious candidates
// for these goldens are "a daemon answered" and "none did". They pin
// the second, and the reasons are worth stating because the first
// looks like the better choice until you try it.
//
// A daemon-backed `fq status` renders live JetStream figures:
// per-stream message counts and each consumer's position. The counts
// are digit-collapsible, but the consumer VERDICT is not — `✓ caught
// up` becomes `◐ slightly behind` whenever the probe lands between a
// heartbeat being published and the projector acking it, and the
// conditional `num pending` line appears and disappears with it. The
// daemon heartbeats on a timer for as long as the fixture lives, so
// that window is not something a barrier can close: a byte-exact
// oracle over it would pin a race, and would eventually fail for
// reasons no diff explains. The daemon-backed rendering is asserted
// structurally instead, three tests below.
//
// Nothing is lost by that trade, because the old goldens never
// exercised the live rendering either. They ran against a store no
// daemon had ever touched, so both streams read `stream not found` and
// the whole `Available` half of the probe — every line the consumer
// section can print — was unreached. It is now covered exhaustively by
// the pure renderer's unit tests (`status/tests.rs`), which can
// construct all six `StreamHealth` shapes without a broker.
//
// What these goldens do pin is the answer this verb exists to give.
// `fq status` is what an operator runs when something is broken, so
// "paired, and nothing is answering" is not its failure path; it is
// its most important output. Byte-exactly: the finding, the reason,
// the sentence naming which sections are consequently absent, and the
// local half — configuration and store-file existence — that survives
// having no daemon at all.
//
// The exit code is 1 rather than 0, which is why these do not use
// `check_golden_edge`: a health gate must fail closed when there is no
// runtime, and stdout must still carry the report. That division is
// `fq doctor --fail-on-issues`'s, and `status_no_daemon_exits_nonzero`
// pins the pair.

/// Run `fq status` against a fixture whose daemon has been stopped,
/// with the tempdir paths and the daemon's random port redacted.
fn check_golden_stopped_daemon(name: &str, args: &[&str]) {
    let mut fixture = EdgeFixture::start();
    let edge_addr = fixture.edge_addr();
    fixture.stop_daemon();
    let (exit, stdout, stderr) = fixture.run_fq(args);
    assert_eq!(
        exit,
        Some(1),
        "fq {args:?} with no daemon must exit non-zero; stderr:\n{stderr}"
    );
    // Paths and the two random ports go first: the digit collapse
    // below would otherwise eat the address before it could be named,
    // leaving `#.#.#.#:#` where the golden should say which endpoint
    // did not answer. What is left to collapse is the errno, which
    // differs by platform and says nothing the message does not.
    let named = stdout
        .replace(&fixture.dir.path().display().to_string(), "<CACHE_DIR>")
        .replace(&edge_addr, "<EDGE_ADDR>")
        .replace(fixture.broker.url(), "<NATS_URL>");
    compare_golden(name, &redact(&named, &["os error"]));
}

#[test]
fn golden_status_human() {
    check_golden_stopped_daemon("status_human", &["status"]);
}

#[test]
fn golden_status_json() {
    check_golden_stopped_daemon("status_json", &["status", "--json"]);
}

/// The daemon-backed rendering, asserted for the facts a live probe
/// can promise. Every section is present, the daemon's own build is
/// named, and the figures that came from the daemon are there — but
/// nothing here pins a consumer's position, which is the value that
/// moves between two calls a second apart.
#[test]
fn status_with_a_daemon_reports_what_only_the_daemon_knows() {
    let fixture = EdgeFixture::start();
    let (exit, stdout, stderr) = fixture.run_fq(&["status"]);
    assert_eq!(exit, Some(0), "stderr:\n{stderr}");

    for section in ["Config", "Daemon", "Stores", "Recovery state"] {
        assert!(stdout.contains(section), "missing {section}:\n{stdout}");
    }
    assert!(stdout.contains("✓ answered at"), "got:\n{stdout}");
    // The streams exist, which is itself the flip: the CLI never
    // connected to the broker, and these were unreachable in every
    // previous incarnation of this golden.
    for stream in ["Stream: fq-events", "Stream: fq-triggers"] {
        assert!(stdout.contains(stream), "missing {stream}:\n{stdout}");
    }
    assert!(
        stdout.contains("consumer fq-projector:"),
        "the probe must reach the durable consumer, not just the stream:\n{stdout}"
    );
    // The projection row count is the daemon's read of its own store,
    // and the seeded fixture has rows in it.
    let rows = stdout
        .lines()
        .find_map(|l| l.trim().strip_prefix("projection rows:"))
        .expect("a projection row count")
        .trim()
        .parse::<i64>()
        .expect("an integer row count");
    assert!(rows > 0, "the fixture's projection is seeded:\n{stdout}");
    // And the recovery block is the seeded world's: `worker-alpha` is
    // stale, which `doctor_human.golden` pins from the same fixture.
    assert!(stdout.contains("Stale workers: 1"), "got:\n{stdout}");
}

/// The daemon's registry census, which is the machinery state
/// `control.status` is the accumulation point for: what this daemon
/// would run, and what it rejected. Read from the daemon's live
/// registry — the client's own agents directory is not consulted.
#[test]
fn status_reports_the_daemons_registry_including_what_it_rejected() {
    let fixture = EdgeFixture::start_with_agents(&agent_definitions());
    let (exit, stdout, stderr) = fixture.run_fq(&["status"]);
    assert_eq!(exit, Some(0), "stderr:\n{stderr}");

    assert!(
        stdout.contains("agents:           2 loaded, 1 rejected"),
        "got:\n{stdout}"
    );
    assert!(
        stdout.contains("notes.md"),
        "a rejected definition is named, not just counted:\n{stdout}"
    );
}

/// The exit-code contract, both halves. A script has to be able to
/// tell "there is a runtime" from "there is not", and an operator has
/// to keep the local half of the answer when there is not — so the
/// finding lands on stdout and the non-zero exit is separate.
#[test]
fn status_without_a_daemon_still_answers_and_exits_nonzero() {
    let mut fixture = EdgeFixture::start();
    let (exit, stdout, stderr) = fixture.run_fq(&["status"]);
    assert_eq!(exit, Some(0), "a live daemon is a healthy status; {stderr}");
    assert!(stdout.contains("✓ answered at"), "got:\n{stdout}");

    fixture.stop_daemon();
    let (exit, stdout, stderr) = fixture.run_fq(&["status"]);
    assert_eq!(
        exit,
        Some(1),
        "no runtime must fail closed for `fq status && …`; stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("no daemon answered"),
        "the absence is reported, not merely signalled by the exit code:\n{stdout}"
    );
    assert!(
        stdout.contains("that is the finding"),
        "an unreachable daemon reads as a diagnosis, not a transport error:\n{stdout}"
    );
    // The half that never needed a daemon is still there — which is
    // now the client's own configuration and nothing else. The store
    // paths used to be here too, derived from that same config; they
    // are the daemon's now, so the absence is explained rather than
    // filled in with a guess about this machine.
    assert!(
        stdout.contains("edge:"),
        "the local half must survive:\n{stdout}"
    );
    assert!(
        stdout.contains("the store paths too: they are the daemon's"),
        "an absent store block must say whose it was:\n{stdout}"
    );
    assert!(
        !stdout.contains("worker db:"),
        "a client with no daemon must not print a store path it guessed:\n{stdout}"
    );
    assert!(
        stderr.contains("no daemon answered"),
        "the non-zero exit must say why on stderr too:\n{stderr}"
    );
}

// The cost goldens (plan Phase 4, verb 13): the same argv and the same
// golden files, now `cost.summary` on the authenticated edge instead
// of the CLI opening the projection for itself. **Byte-identical**,
// and unlike the two roster/event flips before it that is not a
// coincidence worth being surprised by — it is the query. Cost rows
// are `llm_response`, `llm_failure` and `invocation_summary` with a
// non-null `total_cost`, and none of the daemon's own events
// (`system_startup`, `system_recovery`, `worker_orphaned`, heartbeats)
// is any of those. A daemon in the fixture spends nothing, so it
// appears in no row and in no total.
//
// The files below are therefore untouched, which is the whole claim.

#[test]
fn golden_costs_human() {
    check_golden_edge("costs_human", &["costs"], &[]);
}

#[test]
fn golden_costs_json() {
    check_golden_edge("costs_json", &["costs", "--json"], &[]);
}

// REVIEWED GOLDEN CHANGE (plan Phase 4, verb 15) — the third in this
// migration, and the same correction as the first two (the roster at
// `golden_workers_list_human`, the event index at
// `golden_events_query_human`). It is not a golden weakened to make a
// flip pass.
//
// The previous expectation was "1 alive, 1 stale, 1 shutdown" and no
// daemon anywhere in it. For a health report that is not merely an
// unusual world, it is a self-contradictory one: `fq doctor` reports
// on durable execution — workers, in-flight work, ambiguity — and
// every one of those is a thing a *running* daemon has. The old
// golden pinned a verdict on a runtime that could not have produced
// the state being judged, and the verdict it pinned ("issues found":
// a stale worker, a stuck invocation) was the shape of a fold nobody
// was advancing rather than of a system in trouble.
//
// What changes, and it is the roster and nothing else: the daemon's
// own worker row joins the counts, and the fixture's three
// ancient-heartbeat rows are freshened to `alive` before the verb runs
// (see `start_with_agents`), so `1 alive` becomes `4 alive` while
// `1 stale` (worker-alpha, seeded stale) and `1 shutdown`
// (worker-omega) are unmoved — and `stale_ids` still names
// `worker-alpha` alone, which is the assertion that the extra rows are
// healthy ones rather than unnamed additions. Every other section is
// byte-identical: the same in-flight invocation, still stuck, still
// `3a000000`; the same single `tool_error`; no ambiguity, because the
// fixture re-asserts the row startup recovery had (correctly) marked
// ambiguous; no dead letters, because nothing published a trigger to
// exhaust.
//
// Two things follow that are worth stating rather than leaving to be
// noticed. The daemon's worker id never reaches this output — it would
// only appear in `stale_ids`, and a daemon that has gone stale while
// answering its own health check is a failure this golden should show,
// not redact. And the report is now a snapshot of a live system, so
// what pins it is the fixture's barriers (the sweep observed, the
// heartbeats freshened last), the same ones the roster golden depends
// on.
//
// REVIEWED GOLDEN CHANGE (2026-09-06, #37) — the threshold on the
// executions line moves from 30s to 4210s, and the line now names it
// whether or not anything is stuck.
//
// The old number was the stale-*worker* threshold, borrowed on the
// reasoning that an invocation silent for as long as a worker had not
// heartbeated was the same order of signal. It is not: minute-scale
// invocations are what this runtime is for. The threshold is now
// derived from the daemon's own call deadlines — twice the longest a
// single reducer step can legitimately take — which at the fixture's
// (default) configuration is 4210s. The verdict itself is unmoved:
// `3a000000` was last touched in January and is stuck against either
// number, which is why only the threshold text differs. The extra
// `fq events query` line under it is the new pointer at the event the
// sweep emits for the same row.

/// The consumer block's per-consumer counters are machinery readings —
/// how far each durable has been delivered, and what the broker still
/// owes it — and they move with the fixture's own timers (the daemon
/// heartbeats on a schedule while the golden runs). The names, the
/// verdicts and the checked/unhealthy summary are what the golden is
/// pinning; the digits behind them are collapsed (#549).
const VOLATILE_CONSUMER_FIGURES: &[&str] = &[
    ": ok (pending ",
    "\"delivered\":",
    "\"ack_pending\":",
    "\"num_pending\":",
    "\"num_redelivered\":",
    "\"redeliveries\":",
];

#[test]
fn golden_doctor_human() {
    let markers: Vec<&str> = std::iter::once("for ")
        .chain(VOLATILE_CONSUMER_FIGURES.iter().copied())
        .collect();
    check_golden_on_settled_consumers("doctor_human", &["doctor"], &markers);
}

#[test]
fn golden_doctor_json() {
    check_golden_on_settled_consumers(
        "doctor_json",
        &["doctor", "--json"],
        VOLATILE_CONSUMER_FIGURES,
    );
}

/// A doctor golden, taken once every durable exists.
///
/// The daemon's consumers are created by its hosted tasks *after* the
/// edge starts serving, so a report taken the instant the fixture is
/// answerable can legitimately catch one as `missing` — the report is
/// right and the golden is asserting about a moment
/// (<https://github.com/bricef/factor-q/issues/670>). Waiting for the
/// roster to settle keeps the golden pinning the daemon's steady state,
/// which is what it is for, rather than admitting an absence into the
/// expectation file.
fn check_golden_on_settled_consumers(name: &str, args: &[&str], volatile_markers: &[&str]) {
    let fixture = EdgeFixture::start();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let (exit, stdout, stderr) = fixture.run_fq(&["doctor", "--json"]);
        assert_eq!(exit, Some(0), "fq doctor --json; stderr:\n{stderr}");
        let report: serde_json::Value =
            serde_json::from_str(&stdout).expect("doctor --json is JSON");
        let consumers = report["consumers"].as_array().expect("consumers").clone();
        if !consumers.is_empty() && consumers.iter().all(|c| c.get("active").is_some()) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "a durable never appeared: {stdout}"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    check_golden_on(fixture, name, args, volatile_markers);
}

/// What the flip costs, stated: `fq doctor` reports the daemon's
/// health, so with no daemon there is no report — exit 1, and a
/// message that names the absence as the finding rather than leaving
/// `Connection refused` to be read as a bug in the diagnostic.
///
/// This is the one verb where the trade every migrated read made lands
/// on the tool an operator reaches for *because* something is wrong,
/// so the failure text is contract, not decoration.
#[test]
fn doctor_without_a_daemon_says_that_is_the_finding() {
    let mut fixture = EdgeFixture::start();
    // Paired and answering first, so this is not the unpaired path.
    let (exit, stdout, stderr) = fixture.run_fq(&["doctor"]);
    assert_eq!(exit, Some(0), "stderr:\n{stderr}");
    assert!(stdout.contains("factor-q doctor"), "got: {stdout}");

    fixture.stop_daemon();
    let (exit, stdout, stderr) = fixture.run_fq(&["doctor"]);
    assert_eq!(
        exit,
        Some(1),
        "a daemon-less doctor must fail loudly; stdout:\n{stdout}"
    );
    assert!(
        stdout.is_empty(),
        "a failed report must not print a partial verdict; got:\n{stdout}"
    );
    assert!(
        stderr.contains("could not reach the edge at"),
        "the failure must name the edge it could not reach; got:\n{stderr}"
    );
    assert!(
        stderr.contains("that is the finding"),
        "the failure must read as a diagnosis, not a transport error; got:\n{stderr}"
    );
}

/// `--fail-on-issues` and "no daemon" now share exit 1, so the two
/// have to be distinguishable by what they print: a health gate that
/// found problems emits the whole report on stdout, and one that could
/// not ask emits nothing there (asserted above). Without this pair a
/// cron `fq doctor --fail-on-issues || alert` could not tell "the
/// fleet is unhealthy" from "I could not look".
///
/// The fixture's world has issues by construction — a seeded stale
/// worker and a stuck in-flight invocation — which is the same state
/// `doctor_human.golden` pins, so this asserts the exit code the
/// golden's verdict line implies.
#[test]
fn fail_on_issues_exits_nonzero_and_still_prints_the_report() {
    let fixture = EdgeFixture::start();
    let (exit, stdout, stderr) = fixture.run_fq(&["doctor", "--fail-on-issues"]);
    assert_eq!(
        exit,
        Some(1),
        "the fixture's world has issues; stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("Verdict: issues found"),
        "a health gate must still hand over the findings; got:\n{stdout}"
    );
    assert!(
        stderr.contains("doctor found issues"),
        "the non-zero exit must say why; got:\n{stderr}"
    );
}

// REVIEWED GOLDEN CHANGE (plan Phase 4, verb 12) — the second in this
// migration, and the same correction as the first (see the roster
// rationale at `golden_workers_list_human`). It is not a golden
// weakened to make a flip pass.
//
// The previous expectation was nine events and nothing else. That
// listing could only be produced by reading the projection with the
// daemon absent — and for THIS surface that is not merely an unusual
// state, it is a contradictory one: the daemon is what publishes
// events and what projects them, so a store holding events that no
// daemon ever touched describes a world in which nothing could have
// produced them. The projection consumer runs with `filter_subjects:
// Vec::new()` and indexes every subject, so a real `fq events query`
// has ALWAYS shown the daemon's own events — `system_startup`,
// `system_recovery`, and whatever its boot recovery had to say about
// the seeded in-flight work.
//
// Production output does not change with this flip. What changed is
// that the TEST now runs a daemon, so its world finally contains what
// production's always did. The nine seeded rows are still here, still
// in order, with every timestamp, agent, event type, cost and
// invocation byte-identical to before; the daemon's rows join them,
// newest first, and only the values a running daemon minted are
// redacted — by value, not by field list (see
// `redact_event_index_json`). A regression that turned a seeded
// timestamp into `now`, or dropped the log position off a projected
// row, fails here rather than being absorbed.
//
// The rows are also the Event atom's INDEX rows now, not events: no
// payload, plus the `event_id` that reads one back whole through
// `event.get`. The log position is deliberately absent — it is an
// internal locator `event.get` resolves through, not something a
// caller holds. That contract is declared on the atom itself, and
// `edge_event_tail::a_list_row_walks_to_its_whole_event` executes the
// walk.
//
// REVIEWED GOLDEN CHANGE (2026-09-06, #37) — one row added, at the top:
// an `invocation_stuck` for `researcher` / `3a000000`.
//
// It is the same daemon-produced-it correction as the flip above, one
// event later. The fixture seeds an in-flight WAL row whose last step
// boundary is 2026-01-02, and the daemon now runs a stuck sweep on the
// same tick as the stale-worker one — so a row eight months past any
// threshold the daemon can derive is flagged, exactly as
// `doctor_human.golden` has always said it is stuck. The two goldens
// disagreeing would have been the defect; this is them agreeing.
//
// It sorts first because the sweep publishes it after the three
// `worker.orphaned` events of the same tick, and the index is newest
// first. The barrier in `start_with_agents` waits for it to reach the
// projection, so its presence is a fact rather than a race — the same
// treatment the orphan rows already get.
#[test]
fn golden_events_query_human() {
    check_golden_events("events_query_human", &["events", "query"]);
}

#[test]
fn golden_events_query_json() {
    check_golden_events("events_query_json", &["events", "query", "--json"]);
}

// ------------------------------------------------------------------
// The edge-backed goldens (plan Phase 3b): the flipped verbs run the
// same argv against the same golden files — through a live daemon and
// the authenticated edge instead of local SQLite. Each test copies
// the seeded fixture (the daemon opens the stores RW), starts its own
// broker and daemon, pairs once via `fq connect`, and compares the
// unchanged golden: the flip proven byte-identical.
// ------------------------------------------------------------------

/// The conversation of [`INV_COMPLETED`], as the event log records it:
/// the two assistant turns and the tool result between them, stamped at
/// the same instants the WAL fixture uses so the rendered transcript is
/// the same timeline either way.
///
/// This is the transcript fixture's substrate. The WAL seed above
/// describes the same run from the worker's side (it is what
/// `invocation.get` still mines the opening prompt from); these are the
/// facts the Turn atom is folded from, and `fq invocation transcript`
/// now reads both.
fn conversation_events() -> Vec<Event> {
    let agent = AgentId::new(AGENT_RESEARCHER).unwrap();
    let call = || fq_runtime::events::ToolCallId::new("tc-1").unwrap();
    vec![
        // The opening `llm.request`, published (in the real runner)
        // immediately before the provider call that answers it — so it
        // precedes round 1's response in the log, carries the same
        // instant the WAL row's `intent_at` records, and is where the
        // transcript's prompt turn comes from.
        stamp(
            Event::new(
                agent.clone(),
                inv(INV_COMPLETED),
                EventPayload::LlmRequest(fq_runtime::events::LlmRequestPayload {
                    call_id: fixed_uuid(20),
                    model: "claude-haiku".into(),
                    messages: opening_messages(),
                    tools_available: Vec::new(),
                    request_params: fq_runtime::events::RequestParams {
                        effort: None,
                        temperature: None,
                        max_tokens: Some(4096),
                    },
                    origin: LlmCallOrigin::AgentTurn,
                }),
            ),
            19,
            BASE_MS,
        ),
        stamp(
            Event::new(
                agent.clone(),
                inv(INV_COMPLETED),
                EventPayload::LlmResponse(fq_runtime::events::LlmResponsePayload {
                    parts: fq_runtime::events::assistant_parts(
                        Some("Reading the fixture file first.".into()),
                        vec![fq_runtime::events::MessageToolCall {
                            tool_call_id: call(),
                            tool_name: "read_file".into(),
                            parameters: serde_json::json!({"path": "fixture.txt"}),
                        }],
                    ),
                    round: 1,
                    call_id: fixed_uuid(20),
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage {
                        input_tokens: 1_200,
                        output_tokens: 340,
                        cache_read_tokens: 0,
                        cache_write_tokens: 0,
                        cache_write_5m_tokens: None,
                        cache_write_1h_tokens: None,
                        reasoning_tokens: None,
                    },
                    origin: LlmCallOrigin::AgentTurn,
                    parts_withheld: None,
                }),
            ),
            20,
            BASE_MS,
        )
        .with_cost(cost(20, 0.0125, 0.0125, None)),
        stamp(
            Event::new(
                agent.clone(),
                inv(INV_COMPLETED),
                EventPayload::ToolResult(fq_runtime::events::ToolResultPayload {
                    round: 1,
                    tool_name: "read_file".into(),
                    tool_call_id: call(),
                    output: "{\"bytes\":42,\"content\":\"deterministic\"}".into(),
                    is_error: false,
                    error_kind: None,
                    duration_ms: 500,
                }),
            ),
            21,
            BASE_MS + 1_500,
        ),
        stamp(
            Event::new(
                agent,
                inv(INV_COMPLETED),
                EventPayload::LlmResponse(fq_runtime::events::LlmResponsePayload {
                    parts: fq_runtime::events::assistant_parts(
                        Some("The fixture file says: deterministic.".into()),
                        Vec::new(),
                    ),
                    round: 2,
                    call_id: fixed_uuid(22),
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage {
                        input_tokens: 1_400,
                        output_tokens: 120,
                        cache_read_tokens: 0,
                        cache_write_tokens: 0,
                        cache_write_5m_tokens: None,
                        cache_write_1h_tokens: None,
                        reasoning_tokens: None,
                    },
                    origin: LlmCallOrigin::AgentTurn,
                    parts_withheld: None,
                }),
            ),
            22,
            BASE_MS + 3_000,
        )
        .with_cost(cost(22, 0.0125, 0.0125, None)),
    ]
}

struct EdgeFixture {
    daemon: Option<TestChild>,
    dir: tempfile::TempDir,
    xdg: tempfile::TempDir,
    client_config: std::path::PathBuf,
    /// The daemon's edge address — a random port, so it is redacted
    /// out of any golden that renders it (`fq status` names the edge
    /// it dialled).
    addr: String,
    broker: fq_test_support::NatsServer,
    /// Values the fixture derived from the wall clock or from its own
    /// broker (the recent claims' times, the trigger stream's
    /// incarnation), each with the name a golden shows in its place —
    /// redacted by value, so nothing else on their lines is blurred.
    wall_clock: Vec<(String, String)>,
}

impl EdgeFixture {
    /// The plain fixture: stores seeded, event log empty, agent
    /// directory empty. Every golden but the transcript ones renders
    /// folds, which the stores already hold.
    fn start() -> Self {
        Self::start_with_agents(&[])
    }

    /// The fixture with agent definitions on disk before the daemon
    /// boots, so the daemon's live registry holds them (plan Phase 4,
    /// verb 9). Definitions are `(file name, contents)`; a file that
    /// fails to parse is left in deliberately, because the load-error
    /// path is part of `fq agent list`'s contract.
    ///
    /// Declaring agents forces the daemon's pricing guarantee
    /// (ADR-0004) to have something to check, so the config gains a
    /// provider declaring their model with an explicit price. The
    /// override keeps the fixture hermetic: coverage is satisfied from
    /// config, never from the network fetch that `PricingTable::load`
    /// attempts.
    fn start_with_agents(definitions: &[(&str, &str)]) -> Self {
        Self::start_seeded(definitions, Extra::Nothing)
    }

    /// The plain fixture with `count` more events of `invocation`, all
    /// stamped long after anything a test does: the run's recent events,
    /// its newest twenty, are all of them, so a drop made now is not among
    /// them (issue 1070).
    fn start_with_later_events(invocation: &'static str, count: u32) -> Self {
        Self::start_seeded(&[], Extra::LaterEvents(invocation, count))
    }

    /// The plain fixture with `invocation`'s ownership row given a status
    /// this build cannot read, as a newer build or a hand edit leaves one
    /// (issue 1070).
    fn start_with_an_unreadable_row(invocation: &'static str) -> Self {
        Self::start_seeded(&[], Extra::UnreadableRow(invocation))
    }

    fn start_seeded(definitions: &[(&str, &str)], extra: Extra) -> Self {
        // A private seed at the SAME fixed base as the shared fixture
        // (the JSON goldens embed its literal timestamps). Registration
        // times are pinned; only heartbeats are freshened, and that
        // happens after the daemon is up (see `freshen_live_workers`) —
        // the live daemon's stale-worker sweep runs at startup, and an
        // ancient heartbeat on the in-flight row's owner would
        // (correctly) reclassify live work as ambiguous.
        let dir = tempfile::tempdir().expect("edge fixture dir");
        // Started before the stores are seeded: the recent trigger claims
        // are made on this broker's own trigger stream, so their
        // incarnation is the one the daemon will consume.
        let broker = fq_test_support::NatsServer::start();
        let wall_clock = tokio::runtime::Runtime::new()
            .expect("edge fixture runtime")
            .block_on(async {
                seed_at(dir.path(), BASE_MS).await;
                match extra {
                    Extra::Nothing => {}
                    Extra::LaterEvents(invocation, count) => {
                        seed_later_events(dir.path(), invocation, count).await;
                    }
                    Extra::UnreadableRow(invocation) => {
                        let paths = fq_runtime::db::RuntimeDbPaths::under(dir.path());
                        let cp = ControlPlaneStore::open(&paths.control_plane)
                            .await
                            .expect("open control plane");
                        assert!(
                            cp.overwrite_owner_status_for_test(invocation, "paused")
                                .await
                                .expect("write the status"),
                            "the row is there"
                        );
                    }
                }
                let stream_epoch = fq_runtime::EventBus::connect(broker.url())
                    .await
                    .expect("connect the fixture broker")
                    .trigger_stream_epoch();
                let wall_clock = seed_recent_claims(dir.path(), stream_epoch).await;
                let paths = fq_runtime::db::RuntimeDbPaths::under(dir.path());
                let cp = ControlPlaneStore::open(&paths.control_plane)
                    .await
                    .expect("open control plane");
                // The in-flight row's OWNER is the worker named after
                // its agent; give it a live registration so the
                // daemon's recovery sees a live owner and leaves the
                // in-flight work alone. `fq workers list` renders these
                // rows, so their registration times are pinned like
                // every other seeded timestamp.
                for (offset, worker) in [(10_000, "fixer"), (11_000, "researcher")] {
                    cp.register_worker(worker, "golden-host", BASE_MS + offset)
                        .await
                        .expect("register owner worker");
                }
                wall_clock
            });
        let agents_dir = dir.path().join("agents");
        std::fs::create_dir_all(&agents_dir).expect("agents dir");
        for (name, contents) in definitions {
            std::fs::write(agents_dir.join(name), contents).expect("agent definition");
        }

        let daemon_config = dir.path().join("fqd.toml");
        let pricing = if definitions.is_empty() {
            String::new()
        } else {
            format!(
                "\n[providers.anthropic]\nmodels = [\"{FIXTURE_AGENT_MODEL}\"]\n\n\
                 [providers.anthropic.pricing.\"{FIXTURE_AGENT_MODEL}\"]\n\
                 input_per_mtok = 1.0\noutput_per_mtok = 5.0\n"
            )
        };
        // The archive sweeper's first pass comes one interval after start,
        // and until then `fq doctor` says the holds are not yet known
        // rather than none. At the default 10 s a slow run could cross
        // that line mid-test; a day keeps every golden on the near side,
        // which is the state a freshly started daemon reports.
        std::fs::write(
            &daemon_config,
            format!(
                "[edge]\nbind = \"127.0.0.1:0\"\n\n\
                 [worker]\narchive_retry_interval_ms = 86400000\n{pricing}"
            ),
        )
        .expect("fqd.toml");
        let log_path = dir.path().join("daemon.log");
        let log = std::fs::File::create(&log_path).expect("daemon log");
        let log_err = log.try_clone().expect("log handle");
        let mut daemon = TestChild::builder(env!("CARGO_BIN_EXE_fqd"))
            .env("FQ_DAEMON_CONFIG", &daemon_config)
            .env("FQ_NATS_URL", broker.url())
            .env("FQ_CACHE_DIR", dir.path())
            .env("FQ_STATE_DIR", dir.path().join("state"))
            .env("FQ_AGENTS_DIR", dir.path().join("agents"))
            .env("RUST_LOG", "off")
            .env("NO_COLOR", "1")
            .stdout(std::process::Stdio::from(log))
            .stderr(std::process::Stdio::from(log_err))
            .spawn();

        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let text = loop {
            if let Some(status) = daemon.try_wait().expect("poll fqd") {
                let text = std::fs::read_to_string(&log_path).unwrap_or_default();
                panic!("fqd exited during startup with {status:?}\n--- log ---\n{text}");
            }
            let text = std::fs::read_to_string(&log_path).unwrap_or_default();
            if text.contains("- edge is listening on ") {
                break text;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "fqd never logged its edge address\n--- log ---\n{text}"
            );
            std::thread::sleep(Duration::from_millis(100));
        };
        let addr = text
            .lines()
            .find_map(|l| l.trim().strip_prefix("- edge is listening on "))
            .expect("edge addr in log")
            .trim()
            .to_string();
        let token = fq_test_support::admin_token(&dir.path().join("state"));
        let fingerprint = fq_test_support::edge_fingerprint(&dir.path().join("state"));

        // The daemon's startup recovery has (correctly) marked the
        // seeded in-flight row ambiguous: at boot, in-flight work
        // owned by a previous life cannot still be running. The
        // goldens capture a world where that work IS live — so
        // re-assert the row once that recovery has run; the fresh
        // owner heartbeat above keeps the periodic sweep off it for
        // the test's lifetime.
        //
        // "Runtime ready" is NOT a barrier for this: startup recovery
        // is detached, and the ambiguity is applied asynchronously by
        // the coordination consumer reacting to an
        // `invocation.ambiguous` event. Re-asserting on the strength
        // of the log line alone races the daemon — if our write lands
        // first, recovery overwrites it and the goldens see Ambiguous
        // instead of InFlight (#395). So wait for the transition we
        // are compensating for to be OBSERVED, then undo it.
        tokio::runtime::Runtime::new()
            .expect("post-boot runtime")
            .block_on(async {
                let paths = fq_runtime::db::RuntimeDbPaths::under(dir.path());
                let cp = ControlPlaneStore::open(&paths.control_plane)
                    .await
                    .expect("reopen control plane");

                let deadline = std::time::Instant::now() + Duration::from_secs(30);
                loop {
                    let owner = cp
                        .get_invocation_owner(INV_INFLIGHT)
                        .await
                        .expect("read in-flight owner");
                    if owner.map(|o| o.status) == Some(OwnerStatus::Ambiguous) {
                        break;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "startup recovery never marked {INV_INFLIGHT} ambiguous — the fixture \
                         compensates for that transition, so it must observe it first (#395)"
                    );
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }

                cp.upsert_invocation_ownership(
                    INV_INFLIGHT,
                    AGENT_RESEARCHER,
                    BASE_MS + 20_000,
                    OwnerStatus::InFlight,
                )
                .await
                .expect("re-assert in-flight row");

                // The workers that should read `alive` get their
                // heartbeat here — after the daemon's startup sweep,
                // and moments before the verb under test runs — rather
                // than before the daemon was spawned. A worker is alive
                // only as long as its heartbeat is inside the 30s
                // threshold, and fixture startup (two 30s deadlines,
                // a broker, a daemon boot, a pairing) can outlast that
                // under a loaded parallel run. Freshening last shrinks
                // the exposure to the pairing plus one process spawn.
                //
                // `worker-beta` is freshened with them deliberately:
                // seeded `alive` with a 2026-01-02 heartbeat, it is a
                // contradiction the sweep exists to repair, and a
                // fixture should not ask a golden to pin a state the
                // system is actively correcting.
                //
                // Let the sweep finish repairing first, though. It
                // publishes one `worker.orphaned` per alive→stale
                // transition it wins, and freshening mid-sweep steals
                // transitions from it — so how many of those events
                // exist would be decided by a race, and `fq events
                // query` renders them (plan Phase 4, verb 12). Waiting
                // for every ancient-heartbeat row to have been promoted
                // makes the count a fact of the fixture (`worker-beta`,
                // `fixer`, `researcher`; `worker-alpha` is seeded stale
                // and `worker-omega` shutdown, and the sweep only
                // promotes alive rows). The freshening below then puts
                // all three back to `alive`, which is what the roster
                // golden pins — and now pins as an outcome rather than
                // as a race won.
                // Wait for exactly the rows this fixture seeded ancient
                // and alive, by name.
                //
                // The obvious barrier — "no alive row is older than the
                // threshold" — restates the sweep's predicate, and a
                // restatement can disagree with the original. This one
                // did, twice. It compared `now - heartbeat >= threshold`
                // while the sweep selects `heartbeat < now - threshold`,
                // so a row sitting exactly on the threshold was pending
                // here and untouched there. And it considered every
                // alive row, including the daemon's own, which the sweep
                // skips via `self_worker_id` and so will never promote —
                // if that row's heartbeat ever aged past the threshold,
                // the loop could only end at the deadline.
                //
                // Naming the rows removes both, and removes the coupling
                // that produced them: the fixture waits on a fact it
                // established itself rather than on a re-derivation of
                // someone else's rule.
                let deadline = std::time::Instant::now() + Duration::from_secs(30);
                loop {
                    let pending: Vec<String> = cp
                        .list_workers()
                        .await
                        .expect("read worker roster")
                        .into_iter()
                        .filter(|w| {
                            SEEDED_ANCIENT_ALIVE.contains(&w.worker_id.as_str())
                                && w.status == WorkerStatus::Alive
                        })
                        .map(|w| w.worker_id)
                        .collect();
                    if pending.is_empty() {
                        break;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the daemon's stale sweep never promoted {pending:?}; the fixture \
                         freshens after it so the orphan events are counted, not raced"
                    );
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }

                // Then wait for the events, which is a strictly later
                // fact than the roster flips above.
                //
                // The sweep flips the row first and publishes
                // `worker.orphaned` afterwards, so a barrier watching
                // only the roster clears while the events are still in
                // flight — and these goldens pin an exact set of rows
                // that includes them. The usual gate for "read what was
                // just written" is `min_seq`, but the fixture has no
                // sequence to gate with: the daemon minted these, not
                // us. Waiting for the fold to actually hold them is
                // what is left, and it is the fact the golden depends
                // on anyway.
                let proj = ProjectionStore::open_read_only(&paths.projection)
                    .await
                    .expect("open projection read-only");
                let deadline = std::time::Instant::now() + Duration::from_secs(30);
                loop {
                    let orphaned = proj
                        .query_events(
                            &fq_runtime::control_plane::projection::store::EventFilter {
                                agent: None,
                                invocation_id: None,
                                event_type: Some("worker_orphaned"),
                                since: None,
                            },
                            100,
                        )
                        .await
                        .expect("read projected orphan events");
                    if orphaned.len() >= SEEDED_ANCIENT_ALIVE.len() {
                        break;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "only {} of {} `worker_orphaned` events reached the projection; \
                         these goldens pin all of them",
                        orphaned.len(),
                        SEEDED_ANCIENT_ALIVE.len()
                    );
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }

                // The same tick runs the stuck-invocation sweep (#37),
                // and it publishes *after* the roster sweep — so the
                // barrier above can clear while this event is still in
                // flight. The seeded in-flight row's last step boundary
                // is eight months old against any threshold the daemon
                // can derive, so exactly one `invocation.stuck` is due,
                // and the event goldens pin it.
                let deadline = std::time::Instant::now() + Duration::from_secs(30);
                loop {
                    let stuck = proj
                        .query_events(
                            &fq_runtime::control_plane::projection::store::EventFilter {
                                agent: None,
                                invocation_id: None,
                                event_type: Some("invocation_stuck"),
                                since: None,
                            },
                            100,
                        )
                        .await
                        .expect("read projected stuck events");
                    if !stuck.is_empty() {
                        break;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the daemon's stuck sweep never flagged the seeded in-flight row; \
                         the event goldens pin it"
                    );
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }

                for worker in SEEDED_ANCIENT_ALIVE {
                    cp.heartbeat_worker(worker, chrono::Utc::now().timestamp_millis())
                        .await
                        .expect("freshen live worker heartbeat");
                }
            });

        // The client's config names the daemon's actual address as
        // the default edge, so the flipped verbs dial it unchanged.
        let client_config = dir.path().join("fq.toml");
        std::fs::write(&client_config, format!("[edge]\nbind = \"{addr}\"\n"))
            .expect("client fq.toml");

        // Pair once, pinned explicitly: without a terminal there is no
        // trust-on-first-use, so a script passes the fingerprint the
        // daemon wrote beside its identity (#544).
        let xdg = tempfile::tempdir().expect("xdg dir");
        let connect = Command::new(fq_client_binary())
            .args([
                "connect",
                &addr,
                "--token",
                &token,
                "--fingerprint",
                &fingerprint,
            ])
            .env("FQ_CLI_CONFIG", &client_config)
            .env("XDG_CONFIG_HOME", xdg.path())
            .env("RUST_LOG", "off")
            .stdin(std::process::Stdio::piped())
            .output()
            .expect("run fq connect");
        assert!(
            connect.status.success(),
            "fq connect failed:\n{}",
            String::from_utf8_lossy(&connect.stderr)
        );

        EdgeFixture {
            daemon: Some(daemon),
            dir,
            xdg,
            client_config,
            addr,
            broker,
            wall_clock,
        }
    }

    /// `raw` with every wall-clock value this fixture derived replaced
    /// by its name.
    fn name_wall_clock(&self, raw: &str) -> String {
        self.wall_clock
            .iter()
            .fold(raw.to_string(), |out, (value, name)| {
                out.replace(value, name)
            })
    }

    /// The transcript fixture: the plain fixture plus the invocation's
    /// conversation on the event log.
    ///
    /// Published after the daemon is ready, because the daemon is what
    /// provisions the event stream — a publish before that has nothing
    /// to land in. Only the transcript goldens use this: the turns are
    /// projected as they land, so the other flipped goldens
    /// (`invocation show`'s recent-events block) would see a different
    /// world for no reason.
    fn start_with_conversation() -> Self {
        Self::start_with_events(conversation_events())
    }

    /// [`start_with_conversation`](Self::start_with_conversation) over
    /// an arbitrary event list — the seam a negative control needs, so
    /// a test can withhold one event and watch what stops rendering.
    fn start_with_events(events: Vec<Event>) -> Self {
        let fixture = Self::start();
        fixture.publish(&events);
        fixture
    }

    /// Publish `events` on the fixture's broker.
    fn publish(&self, events: &[Event]) {
        tokio::runtime::Runtime::new()
            .expect("conversation runtime")
            .block_on(async {
                let bus = fq_runtime::EventBus::connect(self.broker.url())
                    .await
                    .expect("connect bus");
                for event in events {
                    bus.publish(event).await.expect("publish conversation");
                }
            });
    }

    fn run_fq(&self, args: &[&str]) -> (Option<i32>, String, String) {
        self.run_fq_with_agents_dir(args, &self.agents_dir())
    }

    fn agents_dir(&self) -> std::path::PathBuf {
        self.dir.path().join("agents")
    }

    /// The address the client dials — captured before a stop, since a
    /// stopped daemon still has to be named in what `fq status` prints.
    fn edge_addr(&self) -> String {
        self.addr.clone()
    }

    /// Stop the daemon and wait for it, leaving the pairing and the
    /// stores behind — a client that is configured and paired, talking
    /// to nothing.
    fn stop_daemon(&mut self) {
        if let Some(mut daemon) = self.daemon.take() {
            let _ = daemon.signal(libc::SIGTERM);
            let _ = daemon.wait();
        }
    }

    /// The client's own agents directory is named explicitly, and by
    /// default it is the very directory the daemon loaded from. That
    /// is the A/B this fixture exists to make honest for verb 9:
    /// nothing about the harness changes across the flip, so a golden
    /// that held when `fq agent list` read the disk and still holds
    /// when it reads the daemon's registry is comparing like with
    /// like. Point it somewhere else and the two answers separate —
    /// which is exactly what [`agent_list_reads_the_daemon_not_the_client_disk`]
    /// asserts.
    fn run_fq_with_agents_dir(
        &self,
        args: &[&str],
        agents_dir: &std::path::Path,
    ) -> (Option<i32>, String, String) {
        let out = Command::new(fq_client_binary())
            .args(args)
            .env("FQ_CLI_CONFIG", &self.client_config)
            .env("FQ_CACHE_DIR", self.dir.path())
            .env("FQ_STATE_DIR", self.dir.path().join("state"))
            .env("FQ_AGENTS_DIR", agents_dir)
            // The client's broker, named rather than inherited. No
            // flipped verb connects to it — that is the point of the
            // migration — but `fq status` ECHOES the configuration it
            // resolved, so an inherited `FQ_NATS_URL` (the justfile
            // exports one for the local suites) would put the
            // developer's environment in a golden.
            .env("FQ_NATS_URL", self.broker.url())
            .env("XDG_CONFIG_HOME", self.xdg.path())
            .env("RUST_LOG", "off")
            .env("NO_COLOR", "1")
            .output()
            .expect("run fq");
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }
}

/// The edge-transport variant of [`check_golden`]: same argv, same
/// golden file, the data travels the authenticated edge.
fn check_golden_edge(name: &str, args: &[&str], volatile_markers: &[&str]) {
    check_golden_on(EdgeFixture::start(), name, args, volatile_markers);
}

fn check_golden_on(fixture: EdgeFixture, name: &str, args: &[&str], volatile_markers: &[&str]) {
    let (exit, stdout, stderr) = fixture.run_fq(args);
    assert_eq!(
        exit,
        Some(0),
        "fq {args:?} over the edge should exit 0; stderr:\n{stderr}"
    );
    let actual = redact(&fixture.name_wall_clock(&stdout), volatile_markers);
    compare_golden(name, &actual);
}

/// True if `s[i..i + 36]` is a UUID (8-4-4-4-12 lowercase hex).
fn is_uuid_at(bytes: &[u8], i: usize) -> bool {
    if i + 36 > bytes.len() {
        return false;
    }
    (0..36).all(|k| {
        let c = bytes[i + k];
        match k {
            8 | 13 | 18 | 23 => c == b'-',
            _ => c.is_ascii_hexdigit() && !c.is_ascii_uppercase(),
        }
    })
}

/// Rewrite every runtime-minted UUID to `<UUID>`. Ids in `keep`
/// (fixture identities) stay byte-exact, so the oracle still proves
/// the right invocation was echoed back. Only the mutating goldens
/// need this: the reads render fixture identities alone.
fn redact_uuids(raw: &str, keep: &[&str]) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < bytes.len() {
        if is_uuid_at(bytes, i) {
            let token = &raw[i..i + 36];
            out.push_str(if keep.contains(&token) {
                token
            } else {
                "<UUID>"
            });
            i += 36;
        } else {
            // UUIDs are pure ASCII, so scanning byte-wise is safe: any
            // multi-byte char fails `is_uuid_at` and is copied whole.
            let ch = raw[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Epoch-ms at or after this are a runtime clock read, not one of the
/// fixture's pinned constants: a full day past the fixture epoch, so
/// no seeded offset can reach it and no real `now` can fall short.
const WALL_CLOCK_FLOOR_MS: i64 = BASE_MS + 86_400_000;

/// The host every seeded worker registers under. The daemon's own row
/// carries `local_host_label()` instead — `$HOSTNAME` when the
/// environment exports one — so it is machine-dependent.
const FIXTURE_HOST: &str = "golden-host";

/// The worker roster's volatile fields, redacted **by field** so that
/// which rows exist, in what order, with which status and in-flight
/// count all stay pinned — that set is the answer under test.
///
/// Three things in a live daemon's roster are minted at run time: the
/// daemon's own worker id (its `runtime_id`), the host it reports, and
/// every wall-clock-derived time — the heartbeat ages the human table
/// renders, and the epoch-ms fields of the rows whose heartbeat is
/// current. Line-level digit collapsing would take the in-flight
/// counts with them, so each field is replaced on its own.
fn redact_worker_roster(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for line in redact_uuids(raw, &[]).lines() {
        out.push_str(&redact_worker_line(line));
        out.push('\n');
    }
    out
}

fn redact_worker_line(line: &str) -> String {
    // JSON form: one field per line, so the field name is the key.
    if let Some((key, value)) = json_field(line) {
        let redacted = match key {
            "host" if value.trim_matches('"') != FIXTURE_HOST => Some("\"<HOST>\"".to_string()),
            "registered_at_ms" | "last_heartbeat_ms"
                if value
                    .parse::<i64>()
                    .is_ok_and(|ms| ms >= WALL_CLOCK_FLOOR_MS) =>
            {
                Some("<MS>".to_string())
            }
            _ => None,
        };
        if let Some(redacted) = redacted {
            let prefix = line.len() - line.trim_start().len();
            let comma = if line.ends_with(',') { "," } else { "" };
            return format!("{}\"{key}\": {redacted}{comma}", " ".repeat(prefix));
        }
        return line.to_string();
    }

    // Human form: `worker status hb-age in-flight host`, each field but
    // the last left-padded to a fixed width. Only a numeric age is
    // wall-clock-derived — `stale` and `future` are verdicts and stay.
    let fields: Vec<(usize, &str)> = field_spans(line);
    if fields.len() < 5 || !["alive", "stale", "shutdown"].contains(&fields[1].1) {
        return line.to_string();
    }
    let mut line = line.to_string();
    let (host_at, host) = fields[4];
    if host != FIXTURE_HOST {
        line.replace_range(host_at..host_at + host.len(), "<HOST>");
    }
    let (age_at, age) = fields[2];
    if age.ends_with(['s', 'm', 'h']) && age[..age.len() - 1].parse::<u64>().is_ok() {
        // Replace the whole 10-wide column, not just the token: `0s`
        // and `10s` differ in length, and the padding after them is
        // what keeps the row byte-stable across runs.
        let width = 10.min(line.len() - age_at);
        line.replace_range(age_at..age_at + width, &format!("{:<width$}", "<AGE>"));
    }
    // Last, because widening the first field shifts every span after
    // it: a redacted worker id is 30 columns shorter than the UUID it
    // replaced, and an unpadded row would read as a rendering bug in
    // `fq workers list` rather than as a redaction.
    let (id_at, id) = fields[0];
    if id == "<UUID>" {
        line.replace_range(id_at..id_at + id.len(), &format!("{id:<28}"));
    }
    line
}

/// `("key", "value")` for a `  "key": value[,]` line, else `None`.
fn json_field(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line.trim().split_once(": ")?;
    Some((
        key.strip_prefix('"')?.strip_suffix('"')?,
        value.trim_end_matches(','),
    ))
}

/// Every whitespace-delimited field with its byte offset.
fn field_spans(line: &str) -> Vec<(usize, &str)> {
    let mut spans = Vec::new();
    let mut at = 0;
    while let Some(start) = line[at..].find(|c: char| !c.is_whitespace()) {
        let from = at + start;
        let field = line[from..]
            .split_whitespace()
            .next()
            .expect("non-space run");
        spans.push((from, field));
        at = from + field.len();
    }
    spans
}

/// The wall-clock floor as the event index writes its timestamps —
/// the same rule and the same instant as [`WALL_CLOCK_FLOOR_MS`], in
/// the units this surface renders. RFC3339 with a fixed `+00:00`
/// offset compares lexically in instant order, which is also why the
/// projection can range-scan the column.
fn wall_clock_floor_rfc3339() -> String {
    chrono::DateTime::from_timestamp_millis(WALL_CLOCK_FLOOR_MS)
        .expect("floor is a valid instant")
        .to_rfc3339()
}

/// Every identity the events fixture pins, so [`redact_uuids`] can
/// tell a seeded row's ids from a running daemon's. Derived from the
/// fixture's own constants rather than listed again: a new seeded
/// event joins this set by being seeded.
fn seeded_identities() -> Vec<String> {
    let mut keep: Vec<String> = (1..=99).map(|n| fixed_uuid(n).to_string()).collect();
    keep.extend(
        [
            INV_COMPLETED,
            INV_FAILED,
            INV_INFLIGHT,
            INV_ARCHIVED,
            INV_DONE,
            INV_DROPPED,
        ]
        .iter()
        .map(|id| id.to_string()),
    );
    keep
}

/// The event index's volatile values, redacted **by value**: every
/// deterministic figure in the answer stays literal, and only values a
/// running daemon minted are replaced.
///
/// Three kinds, and each rule is a property of the value rather than a
/// field name — so a regression that turned a seeded value into a
/// runtime one still fails here rather than being absorbed:
///
/// * **UUIDs** — every id outside the fixture's own set
///   ([`seeded_identities`]) is runtime-minted. The daemon's system
///   events correlate on its runtime id, so that is their invocation.
/// * **Timestamps** — at or after the wall-clock floor (a full day
///   past the fixture epoch), a clock read rather than a seeded
///   constant.
/// * **Log positions** — the fixture seeds its index rows directly, so
///   they have none and render `null`; every row a daemon projected
///   carries the position it was delivered at. A present `seq` is
///   therefore a runtime value, and a `null` one is the fixture
///   saying, accurately, that no log ever carried that row.
///
/// Every rule is a property of one value, so this walks lines rather
/// than re-serialising a parsed document: the golden is the verb's own
/// rendering, field order included, and a round trip through
/// `serde_json::Value` would re-sort it.
fn redact_event_index_json(raw: &str) -> String {
    let keep = seeded_identities();
    let keep: Vec<&str> = keep.iter().map(String::as_str).collect();
    let floor = wall_clock_floor_rfc3339();
    redact_uuids(raw, &keep)
        .lines()
        .map(|line| {
            let Some((key, value)) = json_field(line) else {
                return line.to_string();
            };
            let redacted = match key {
                "timestamp" if *value.trim_matches('"') >= *floor => "\"<TIME>\"",
                "seq" if value != "null" => "\"<SEQ>\"",
                _ => return line.to_string(),
            };
            let indent = line.len() - line.trim_start().len();
            let comma = if line.ends_with(',') { "," } else { "" };
            format!("{}\"{key}\": {redacted}{comma}", " ".repeat(indent))
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

/// [`redact_event_index_json`]'s rules applied to the human table,
/// where a row is `timestamp agent event cost event-id`.
///
/// The last column used to be an invocation truncated to 8 characters,
/// which [`redact_uuids`] could not recognise as an id at all — so the
/// row's own timestamp had to say whether that prefix was minted at run
/// time. It is now the event's whole identity, the one `fq events get`
/// takes, and it is matched against the seeded set in full rather than
/// by prefix.
///
/// The timestamp test still leads, because it is what distinguishes a
/// seeded row from a daemon-minted one; the identity check is what
/// keeps a seeded id literal if it ever meets it.
fn redact_event_index_human(raw: &str) -> String {
    let floor = wall_clock_floor_rfc3339();
    let seeded = seeded_identities();
    raw.lines()
        .map(|line| {
            let fields = field_spans(line);
            // The timestamp column is rendered to second precision.
            let runtime = fields
                .first()
                .is_some_and(|(_, ts)| ts.len() == 19 && *ts >= &floor[..19]);
            if !runtime {
                return line.to_string();
            }
            let mut line = line.to_string();
            // The identity last-but-one in the replace order: the
            // timestamp column is fixed-width, so rewriting it first
            // would shift the span the identity was found at.
            if let Some((at, event_id)) = fields.get(4)
                && !seeded.iter().any(|s| s == event_id)
            {
                line.replace_range(at..&(at + event_id.len()), "<EVENT_ID>");
            }
            // The whole 20-wide column, not just the token: the
            // padding after it is what keeps the row byte-stable.
            let (at, _) = fields[0];
            let width = 20.min(line.len() - at);
            line.replace_range(at..at + width, &format!("{:<width$}", "<TIME>"));
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

/// The event-index goldens' harness (plan Phase 4, verb 12): a live
/// daemon, and the answer redacted by value.
fn check_golden_events(name: &str, args: &[&str]) {
    let fixture = EdgeFixture::start();
    let (exit, stdout, stderr) = fixture.run_fq(args);
    assert_eq!(
        exit,
        Some(0),
        "fq {args:?} over the edge should exit 0; stderr:\n{stderr}"
    );
    let plain = redact(&stdout, &[]);
    let actual = if args.contains(&"--json") {
        redact_event_index_json(&plain)
    } else {
        redact_event_index_human(&plain)
    };
    compare_golden(name, &actual);
}

/// The roster goldens' harness: [`check_golden_edge`] with the
/// worker-specific field redaction (plan Phase 4, verb 21).
fn check_golden_roster(name: &str, args: &[&str]) {
    let fixture = EdgeFixture::start();
    let (exit, stdout, stderr) = fixture.run_fq(args);
    assert_eq!(
        exit,
        Some(0),
        "fq {args:?} over the edge should exit 0; stderr:\n{stderr}"
    );
    let actual = redact_worker_roster(&redact(&stdout, &[]));
    compare_golden(name, &actual);
}

/// The drop goldens' harness (plan Phase 4, verb 18). Unlike the read
/// goldens this one MUTATES, so it takes a private fixture — daemon,
/// broker and stores all its own — and unlike them it needs a daemon
/// at all: dropping is now an `invocation.drop` command on the edge,
/// and the identities it prints come back from the gated read that
/// follows. The event id is minted per run, so it redacts to `<UUID>`.
fn check_golden_drop(name: &str, args: &[&str]) {
    check_golden_drop_of(name, args, INV_INFLIGHT);
}

/// [`check_golden_drop`] of `invocation`, whose id stays in the output.
fn check_golden_drop_of(name: &str, args: &[&str], invocation: &str) {
    let fixture = EdgeFixture::start();
    let (exit, stdout, stderr) = fixture.run_fq(args);
    assert_eq!(
        exit,
        Some(0),
        "fq {args:?} over the edge should exit 0; stderr:\n{stderr}"
    );
    let actual = redact_uuids(&redact(&stdout, &[]), &[invocation]);
    compare_golden(name, &actual);
}

#[test]
fn golden_invocation_list_human() {
    check_golden_edge("invocation_list_human", &["invocation", "list"], &["ago"]);
}

#[test]
fn golden_invocation_list_json() {
    check_golden_edge(
        "invocation_list_json",
        &["invocation", "list", "--json"],
        &[],
    );
}

#[test]
fn golden_invocation_show_human() {
    check_golden_edge(
        "invocation_show_human",
        &["invocation", "show", INV_COMPLETED],
        &["ago"],
    );
}

#[test]
fn golden_invocation_show_json() {
    check_golden_edge(
        "invocation_show_json",
        &["invocation", "show", INV_COMPLETED, "--json"],
        &[],
    );
}

// The transcript goldens (plan Phase 4, verb 20): the same argv and
// the same golden files, now composed from `turn.list` (the Turn atom,
// folded from the event log) with the opening prompt from
// `invocation.get`. Byte-identical output across a change of substrate
// is the whole claim, so the files below are untouched.

// The drop goldens (plan Phase 4, verb 18): the same argv and the
// same golden files, now a command on the edge instead of a control
// request plus a client-side store write. They moved here from
// `golden_commands.rs` because that harness runs `fq` against seeded
// stores with no daemon, and a drop without a daemon is exactly what
// this flip retires. Byte-identical output across the change of
// substrate is the whole claim, so the files below are untouched.

#[test]
fn golden_invocation_drop_human() {
    check_golden_drop(
        "invocation_drop_human",
        &[
            "invocation",
            "drop",
            INV_INFLIGHT,
            "--reason",
            "golden fixture drop",
        ],
    );
}

/// A drop of a run that has ended succeeds, and says so: the request is
/// recorded beside the ending the run had already reached (issue 1070).
#[test]
fn golden_invocation_drop_of_a_finished_run_human() {
    check_golden_drop_of(
        "invocation_drop_finished_human",
        &[
            "invocation",
            "drop",
            INV_FAILED,
            "--reason",
            "golden fixture drop",
        ],
        INV_FAILED,
    );
}

/// A drop of a run that completed long before, with no request on
/// record: the run had already ended (issue 1070).
#[test]
fn golden_invocation_drop_of_a_run_completed_long_ago_human() {
    check_golden_drop_of(
        "invocation_drop_completed_long_ago_human",
        &[
            "invocation",
            "drop",
            INV_DONE,
            "--reason",
            "golden fixture drop",
        ],
        INV_DONE,
    );
}

/// A drop of a run with more later events than its recent list holds:
/// the command reads its own event by the id the receipt names, not from
/// that list, and says what the drop found (issue 1070).
#[test]
fn golden_invocation_drop_behind_later_events_human() {
    let fixture = EdgeFixture::start_with_later_events(INV_DONE, 25);
    let args = [
        "invocation",
        "drop",
        INV_DONE,
        "--reason",
        "golden fixture drop",
    ];
    let (exit, stdout, stderr) = fixture.run_fq(&args);
    assert_eq!(
        exit,
        Some(0),
        "fq {args:?} over the edge should exit 0; stderr:\n{stderr}"
    );
    let actual = redact_uuids(&redact(&stdout, &[]), &[INV_DONE]);
    compare_golden("invocation_drop_behind_later_events_human", &actual);
}

/// A drop of a run whose ownership row this build cannot read: the drop
/// is recorded, reading it back fails, and the command says both and
/// exits 0, never that the drop failed (issue 1070).
#[test]
fn golden_invocation_drop_of_an_unreadable_row_human() {
    let fixture = EdgeFixture::start_with_an_unreadable_row(INV_DONE);
    let args = [
        "invocation",
        "drop",
        INV_DONE,
        "--reason",
        "golden fixture drop",
    ];
    let (exit, stdout, stderr) = fixture.run_fq(&args);
    assert_eq!(
        exit,
        Some(0),
        "fq {args:?} over the edge should exit 0; stderr:\n{stderr}"
    );
    let actual = redact_uuids(&redact(&stdout, &[]), &[INV_DONE]);
    compare_golden("invocation_drop_of_an_unreadable_row_human", &actual);
}

/// A second drop of a run a drop ended: an earlier drop had ended it, its
/// request is the one the record keeps, and the ending is provisional,
/// since no archive of it will come (issue 1070).
#[test]
fn golden_invocation_drop_of_a_dropped_run_human() {
    check_golden_drop_of(
        "invocation_drop_of_a_dropped_run_human",
        &[
            "invocation",
            "drop",
            INV_DROPPED,
            "--reason",
            "golden fixture drop",
        ],
        INV_DROPPED,
    );
}

/// The same, as JSON: the case, the provisional ending, and the earlier
/// request exact.
#[test]
fn golden_invocation_drop_of_a_dropped_run_json() {
    check_golden_drop_of(
        "invocation_drop_of_a_dropped_run_json",
        &[
            "invocation",
            "drop",
            INV_DROPPED,
            "--reason",
            "golden fixture drop",
            "--json",
        ],
        INV_DROPPED,
    );
}

/// A second drop of a completed run that already has a request on
/// record: the run had already ended when this drop was requested, though
/// the first request reads as made while it ran (issue 1070).
#[test]
fn golden_invocation_drop_with_an_earlier_request_human() {
    check_golden_drop_of(
        "invocation_drop_with_an_earlier_request_human",
        &[
            "invocation",
            "drop",
            INV_COMPLETED,
            "--reason",
            "golden fixture drop",
        ],
        INV_COMPLETED,
    );
}

/// `show` of a run a drop ended: who ended it, and the request, its
/// reason one line with its control characters escaped and its length cut
/// (issue 1070).
#[test]
fn golden_invocation_show_dropped_human() {
    check_golden_edge(
        "invocation_show_dropped_human",
        &["invocation", "show", INV_DROPPED],
        &["ago"],
    );
}

#[test]
fn golden_invocation_drop_json() {
    check_golden_drop(
        "invocation_drop_json",
        &[
            "invocation",
            "drop",
            INV_INFLIGHT,
            "--reason",
            "golden fixture drop",
            "--json",
        ],
    );
}

#[test]
fn golden_transcript_human() {
    check_golden_on(
        EdgeFixture::start_with_conversation(),
        "transcript_human",
        &["invocation", "transcript", INV_COMPLETED],
        &[],
    );
}

#[test]
fn golden_transcript_full_human() {
    check_golden_on(
        EdgeFixture::start_with_conversation(),
        "transcript_full_human",
        &["invocation", "transcript", INV_COMPLETED, "--full"],
        &[],
    );
}

#[test]
fn golden_transcript_json() {
    check_golden_on(
        EdgeFixture::start_with_conversation(),
        "transcript_json",
        &["invocation", "transcript", INV_COMPLETED, "--json"],
        &[],
    );
}

/// The negative control for "the opening prompt is a Turn".
///
/// The transcript's prompt block is folded from the invocation's
/// opening `llm.request` event and from nothing else. Publish the same
/// conversation with that one event withheld and the prompt must
/// vanish — while every entry after it renders unchanged, so this is
/// the prompt going missing, not the transcript.
///
/// What makes it a control rather than a tautology: the fixture's
/// worker WAL still holds `req-1`'s stored `request_payload`, carrying
/// the very system/user pair the goldens print (see `seed_at`). That
/// is the record the deleted `invocation.get{with_prompt}` path read.
/// If any WAL-backed read were still supplying the prompt, it would
/// render here regardless of the event log. It does not.
#[test]
fn the_transcripts_prompt_comes_from_the_llm_request_event() {
    let present = EdgeFixture::start_with_conversation();
    let (exit, stdout, stderr) = present.run_fq(&["invocation", "transcript", INV_COMPLETED]);
    assert_eq!(exit, Some(0), "stderr:\n{stderr}");
    assert!(
        stdout.contains("── prompt ──") && stdout.contains("You are a deterministic fixture."),
        "with the llm.request event, the prompt renders; got:\n{stdout}"
    );

    let withheld = EdgeFixture::start_with_events(
        conversation_events()
            .into_iter()
            .filter(|e| !matches!(e.payload, EventPayload::LlmRequest(_)))
            .collect(),
    );
    let (exit, stdout, stderr) = withheld.run_fq(&["invocation", "transcript", INV_COMPLETED]);
    assert_eq!(exit, Some(0), "stderr:\n{stderr}");
    assert!(
        !stdout.contains("── prompt ──"),
        "no llm.request event, no prompt block; got:\n{stdout}"
    );
    assert!(
        !stdout.contains("You are a deterministic fixture."),
        "the WAL still holds this prompt — nothing may read it back; got:\n{stdout}"
    );
    assert!(
        stdout.contains("Reading the fixture file first.")
            && stdout.contains("── tool result: read_file ──"),
        "the rest of the conversation is untouched; got:\n{stdout}"
    );
}

// REVIEWED GOLDEN CHANGE (plan Phase 4, verb 21) — the one in this
// migration, and here is why it is not a golden weakened to make a
// flip pass.
//
// The previous expectation was three workers, one of them `alive`
// with a heartbeat from 2026-01-02. That roster was wrong twice over:
//
//   * It described a store no daemon had ever touched. The daemon
//     self-registers its own worker row at startup (`run_daemon`, and
//     that has always been true) — so an operator running `fq workers
//     list` against a live system has ALWAYS seen that row. The old
//     golden could only be produced by reading the store with the
//     daemon absent, which is not a state operators read from.
//   * `alive` with a stale heartbeat is a contradiction the system
//     actively repairs: the coordination consumer's sweep promotes
//     such a row to `stale` on sight (first tick immediately, then
//     every 10s). The fixture now freshens that worker's heartbeat
//     instead, so the row is self-consistent rather than pinned
//     mid-repair.
//
// Production output does not change with this flip. What changed is
// that the TEST now runs a daemon, so its world finally contains what
// production's always did. The listing still covers all three
// statuses — `alive` (the daemon's own row, both owner workers,
// `worker-beta`), `stale` (`worker-alpha`), `shutdown`
// (`worker-omega`) — and the row set, its order, every status and
// every in-flight count stay pinned; only runtime-minted identity and
// wall-clock time are redacted, by field.
#[test]
fn golden_workers_list_human() {
    check_golden_roster("workers_list_human", &["workers", "list"]);
}

#[test]
fn golden_workers_list_json() {
    check_golden_roster("workers_list_json", &["workers", "list", "--json"]);
}

#[test]
fn golden_workers_show_human() {
    check_golden_edge(
        "workers_show_human",
        &["workers", "show", "worker-alpha"],
        &["ago", "age"],
    );
}

#[test]
fn golden_workers_show_json() {
    check_golden_edge(
        "workers_show_json",
        &["workers", "show", "worker-alpha", "--json"],
        &[],
    );
}

// ------------------------------------------------------------------
// The Agent view goldens (plan Phase 4, verb 9).
//
// Verb 9 shipped with no goldens at all, so these are written FIRST,
// against the CLI's own disk read, and only then is the verb moved
// onto the daemon's live registry. Without that order "byte-identical"
// is a claim no test can refute.
// ------------------------------------------------------------------

/// The model the fixture's definitions name. Declared in the daemon's
/// config with an explicit price so the ADR-0004 pricing guarantee is
/// satisfied offline. Spelled out again inside each definition below —
/// they are `&'static str` and cannot interpolate it — so the daemon
/// refusing to start is what a mismatch looks like.
const FIXTURE_AGENT_MODEL: &str = "claude-haiku-4-5";

/// Two definitions the registry loads and one it rejects. The reject
/// is a plain markdown file with no frontmatter — the most ordinary
/// way an agents directory acquires one (someone drops a note in it) —
/// and its error text is fixed, so it belongs in a golden.
fn agent_definitions() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "researcher.md",
            "---\nname: researcher\nmodel: claude-haiku-4-5\ntools:\n  - builtin__exec\n\
             budget: 1.00\n---\n\nYou research.\n",
        ),
        (
            "fixer.md",
            "---\nname: fixer\nmodel: claude-haiku-4-5\ntools:\n  - builtin__exec\n  \
             - builtin__file_read\n---\n\nYou fix.\n",
        ),
        ("notes.md", "# Scratch notes\n\nNot an agent definition.\n"),
    ]
}

/// Run `fq agent list` against a fixture whose daemon loaded
/// `definitions`, with the agents directory redacted (it is a
/// tempdir, and the rendered rows name it in every `path=`).
fn check_golden_agents(name: &str, args: &[&str], definitions: &[(&str, &str)]) {
    let fixture = EdgeFixture::start_with_agents(definitions);
    let (exit, stdout, stderr) = fixture.run_fq(args);
    assert_eq!(
        exit,
        Some(0),
        "fq {args:?} should exit 0; stderr:\n{stderr}"
    );
    let agents_dir = fixture.agents_dir().display().to_string();
    compare_golden(name, &stdout.replace(&agents_dir, "<AGENTS_DIR>"));
}

// REVIEWED GOLDEN CHANGE (plan Phase 4, verb 9) — one line, and only
// after both goldens were first captured against the old disk read.
//
// Every agent row and the whole error block are byte-identical across
// the flip. What changed is the provenance line, because the old one
// named a directory: `Loaded 2 agent(s) from <dir>:` and `No agents
// found in <dir>`. There is no directory in the daemon's answer, and
// printing the CLIENT's configured path over rows the DAEMON computed
// would reintroduce exactly the skew this flip removes — the client's
// path can name a directory the daemon never read. The rows carry
// `path=` each, so the "which file?" question is still answered, per
// row, by the daemon.
#[test]
fn golden_agent_list_human() {
    check_golden_agents("agent_list_human", &["agent", "list"], &agent_definitions());
}

/// An agents directory with nothing in it.
#[test]
fn golden_agent_list_empty_human() {
    check_golden_agents("agent_list_empty_human", &["agent", "list"], &[]);
}

/// The skew, gone by construction: the client's own agents directory
/// holds a different definition entirely, and the listing reports the
/// daemon's registry regardless. Before the flip this test would have
/// printed `client-only` — that disagreement, between what an operator
/// reads and what the daemon would run, is what verb 9 was moved for.
#[test]
fn agent_list_reads_the_daemon_not_the_client_disk() {
    let fixture = EdgeFixture::start_with_agents(&agent_definitions());
    let elsewhere = fixture.dir.path().join("client-agents");
    std::fs::create_dir_all(&elsewhere).expect("client agents dir");
    std::fs::write(
        elsewhere.join("client-only.md"),
        "---\nname: client-only\nmodel: claude-haiku-4-5\n---\n\nOnly on the client's disk.\n",
    )
    .expect("client-only definition");

    let (exit, stdout, stderr) = fixture.run_fq_with_agents_dir(&["agent", "list"], &elsewhere);
    assert_eq!(exit, Some(0), "stderr:\n{stderr}");
    assert!(
        !stdout.contains("client-only"),
        "the client's own directory must not be read; got:\n{stdout}"
    );
    for daemon_side in ["researcher", "fixer", "notes.md"] {
        assert!(
            stdout.contains(daemon_side),
            "the daemon's registry must be what is listed ({daemon_side}); got:\n{stdout}"
        );
    }
}

/// What the flip costs, stated: the listing now needs the daemon that
/// holds the registry, so "I could not ask" is exit 1 with an
/// operator-facing reason — never an empty listing, which would read
/// as "this daemon has no agents".
///
/// This test replaces a golden that pinned `Agent directory <dir> does
/// not exist (resolved: <dir>)`. That message described the CLI
/// reading its own configured path, and there is no longer a path to
/// read; it was captured before the flip (its golden is in this
/// commit's history) and is answered here by the behaviour that took
/// its place.
#[test]
fn agent_list_without_a_daemon_reports_why() {
    let mut fixture = EdgeFixture::start_with_agents(&agent_definitions());
    // Paired first, so this is not the unpaired path — the client has
    // a connection and the daemon behind it is gone.
    let (exit, stdout, _) = fixture.run_fq(&["agent", "list"]);
    assert_eq!(
        exit,
        Some(0),
        "the fixture pairs and lists before the daemon is stopped"
    );
    assert!(stdout.contains("researcher"), "got: {stdout}");

    fixture.stop_daemon();
    let (exit, stdout, stderr) = fixture.run_fq(&["agent", "list"]);
    assert_eq!(
        exit,
        Some(1),
        "a daemon-less listing must fail loudly; stdout:\n{stdout}"
    );
    assert!(
        stdout.is_empty(),
        "a failed listing must not print a partial answer; got:\n{stdout}"
    );
    assert!(
        stderr.contains("could not reach the edge at") && stderr.contains("Connection refused"),
        "the failure must name the edge it could not reach; got:\n{stderr}"
    );
}

// ------------------------------------------------------------------
// The DeadLetter atom goldens (plan Phase 4, verb 7).
//
// The same argv and the same golden files, now `dead_letter.list` on
// the authenticated edge instead of the CLI running its own ephemeral
// scan against the bus. They moved here from `golden_commands.rs`
// because that harness drives `fq` against a broker with no daemon,
// which is exactly what this flip retires. Byte-identical output
// across the change of substrate is the whole claim, so the files are
// untouched.
//
// A live daemon does NOT change the answer, and that is worth stating
// because it is where two earlier flips found their goldens pinning an
// impossible world. A dead letter is a `Failed` event with
// `error_kind = TriggerExhausted`, published only by the dispatcher's
// inline emitter or by the advisory watcher — both of which need a
// trigger to actually exhaust its deliveries. The fixture publishes no
// triggers, so none of the daemon's own events (startup, recovery,
// worker registration, heartbeats) is one: the roster grew when `fq
// workers list` gained a daemon, and this listing does not.
// ------------------------------------------------------------------

/// The trigger identities the fixture's two dead letters carry. Fixed,
/// and kept byte-exact through redaction, because `dead_letters
/// requeue` prints the id of the trigger it re-ran: the golden proves
/// the right dead letter was selected, not merely that some id came
/// back.
const DEAD_LETTER_TRIGGER_OLDER: u32 = 31;
const DEAD_LETTER_TRIGGER_NEWER: u32 = 32;
const DEAD_LETTER_TRIGGER_UNCHECKED: u32 = 33;
const DEAD_LETTER_TRIGGER_STARTED: u32 = 34;

/// The invocation the unchecked dead letter's claim named: the run an
/// operator is told to look at before requeueing it.
const INV_HELD: &str = "6b000000-0000-7000-8000-000000000006";

/// The run of the trigger whose dead letter `dead_letter.requeue` refuses
/// because its start is on record: its claim, on the fixture broker's own
/// trigger stream, is marked durably started and names it.
const INV_STARTED: &str = "6c000000-0000-7000-8000-00000000000c";

/// A dead-letter event exactly as both emitters shape it (the
/// operator-module broker tests pin the emitters to this contract).
///
/// `trigger_id` is `Option` because the emitters record one only when
/// they could read the original trigger — the advisory path never
/// invents an id for a trigger that has aged off the stream. That is
/// the shape `dead_letter.requeue` refuses, so the fixture has to be
/// able to build it.
fn dead_letter_event(
    agent: &str,
    trigger_seq: u64,
    trigger_id: Option<Uuid>,
    source: &str,
    payload: serde_json::Value,
    seq: u32,
    at_ms: i64,
) -> Event {
    use fq_runtime::dead_letter::{
        DEAD_LETTER_PAYLOAD_KEY, DEAD_LETTER_SOURCE_KEY, DEAD_LETTER_STREAM_SEQ_KEY,
        DEAD_LETTER_SUBJECT_KEY, DEAD_LETTER_TRIGGER_ID_KEY,
    };
    let event = Event::new(
        AgentId::new(agent).unwrap(),
        Uuid::now_v7(),
        EventPayload::Failed(fq_runtime::events::FailedPayload {
            error_kind: FailureKind::TriggerExhausted,
            error_message: format!("trigger exhausted after 5 deliveries (limit 5) [{source}]"),
            phase: FailurePhase::Setup,
            partial_totals: InvocationTotals::default(),
            detail: None,
        }),
    )
    .annotate(
        DEAD_LETTER_SUBJECT_KEY,
        serde_json::json!(fq_runtime::events::subjects::trigger(agent)),
    )
    .annotate(DEAD_LETTER_PAYLOAD_KEY, payload)
    .annotate(DEAD_LETTER_STREAM_SEQ_KEY, serde_json::json!(trigger_seq))
    .annotate(DEAD_LETTER_SOURCE_KEY, serde_json::json!(source));
    let event = match trigger_id {
        Some(id) => event.annotate(
            DEAD_LETTER_TRIGGER_ID_KEY,
            serde_json::json!(id.to_string()),
        ),
        None => event,
    };
    stamp(event, seq, at_ms)
}

/// Two dead letters for `researcher` (older trigger seq 11, newer 12)
/// plus one ordinary failure. The third is the negative control: it
/// lands on the very same `fq.agent.researcher.failed` subject the
/// atom reads, so only the `error_kind` predicate keeps it out of the
/// listing.
///
/// Both dead letters name their trigger, which is what makes them
/// requeueable — and which the listing goldens are deliberately blind
/// to: a `DeadLetter` does not carry the identity as a field, so those
/// files are untouched by its arrival here.
fn dead_letter_events() -> Vec<Event> {
    vec![
        dead_letter_event(
            AGENT_RESEARCHER,
            11,
            Some(fixed_uuid(DEAD_LETTER_TRIGGER_OLDER)),
            "inline",
            serde_json::json!({"n": 1}),
            21,
            BASE_MS,
        ),
        dead_letter_event(
            AGENT_RESEARCHER,
            12,
            Some(fixed_uuid(DEAD_LETTER_TRIGGER_NEWER)),
            "advisory",
            serde_json::json!({"n": 2}),
            22,
            BASE_MS + 1_000,
        ),
        stamp(
            Event::new(
                AgentId::new(AGENT_RESEARCHER).unwrap(),
                Uuid::now_v7(),
                EventPayload::Failed(fq_runtime::events::FailedPayload {
                    error_kind: FailureKind::RuntimeError,
                    error_message: "ordinary failure".into(),
                    phase: FailurePhase::Setup,
                    partial_totals: InvocationTotals::default(),
                    detail: None,
                }),
            ),
            23,
            BASE_MS + 2_000,
        ),
    ]
}

#[test]
fn golden_dead_letters_list_human() {
    check_golden_on(
        EdgeFixture::start_with_events(dead_letter_events()),
        "dead_letters_list_human",
        &["dead-letters", "list"],
        &[],
    );
}

#[test]
fn golden_dead_letters_list_json() {
    check_golden_on(
        EdgeFixture::start_with_events(dead_letter_events()),
        "dead_letters_list_json",
        &["dead-letters", "list", "--json"],
        &[],
    );
}

/// A dead letter the advisory watch wrote without checking whether the
/// trigger's run started (#967): it held its verdict, because a copy of
/// the trigger was still handling the claim, until its limit ran out. The
/// fact rides on the event's `start_unchecked` annotation, through the
/// edge's `dead_letter.list`, to the listing an operator reads before a
/// requeue: the human listing gives it a line naming the invocation to
/// check, and the JSON carries the field. A fixture of its own, so the
/// two listings above, whose dead letters were checked, are untouched.
fn unchecked_dead_letter_events() -> Vec<Event> {
    vec![
        dead_letter_event(
            AGENT_RESEARCHER,
            13,
            Some(fixed_uuid(DEAD_LETTER_TRIGGER_UNCHECKED)),
            "advisory",
            serde_json::json!({"n": 3}),
            24,
            BASE_MS,
        )
        .annotate(
            fq_runtime::dead_letter::DEAD_LETTER_START_UNCHECKED_KEY,
            serde_json::json!({
                "reason": "a copy of the trigger is still handling its claim",
                "invocation_id": INV_HELD,
            }),
        ),
    ]
}

#[test]
fn golden_dead_letters_list_unchecked_human() {
    check_golden_on(
        EdgeFixture::start_with_events(unchecked_dead_letter_events()),
        "dead_letters_list_unchecked_human",
        &["dead-letters", "list"],
        &[],
    );
}

#[test]
fn golden_dead_letters_list_unchecked_json() {
    check_golden_on(
        EdgeFixture::start_with_events(unchecked_dead_letter_events()),
        "dead_letters_list_unchecked_json",
        &["dead-letters", "list", "--json"],
        &[],
    );
}

/// A dead letter the advisory watch wrote for an advisory from an earlier
/// incarnation of the trigger stream (#1054), shaped as the watch writes
/// it: under the system sentinel, with an empty subject, no payload and no
/// trigger id, and the `unattributed` annotation saying why. Its sequence
/// is the earlier stream's. The human listing gives it a line saying why it
/// names no trigger, and the JSON carries the field. A fixture of its own,
/// so the listings above are untouched.
fn unattributed_dead_letter_events() -> Vec<Event> {
    vec![
        dead_letter_event(
            AgentId::SYSTEM_STR,
            7,
            None,
            "advisory",
            serde_json::Value::Null,
            25,
            BASE_MS,
        )
        .annotate(
            fq_runtime::dead_letter::DEAD_LETTER_SUBJECT_KEY,
            serde_json::json!(""),
        )
        .annotate(
            fq_runtime::dead_letter::DEAD_LETTER_UNATTRIBUTED_KEY,
            serde_json::json!(
                "its advisory came from an earlier incarnation of the trigger stream (emitted \
                 2026-01-02T02:58:00Z, before the stream was created at 2026-01-02T03:00:00Z), \
                 so its sequence is that stream's, whose messages went with it"
            ),
        )
        .annotate(
            fq_runtime::dead_letter::DEAD_LETTER_UNATTRIBUTED_KIND_KEY,
            serde_json::json!("earlier_incarnation"),
        ),
    ]
}

#[test]
fn golden_dead_letters_list_unattributed_human() {
    check_golden_on(
        EdgeFixture::start_with_events(unattributed_dead_letter_events()),
        "dead_letters_list_unattributed_human",
        &["dead-letters", "list"],
        &[],
    );
}

#[test]
fn golden_dead_letters_list_unattributed_json() {
    check_golden_on(
        EdgeFixture::start_with_events(unattributed_dead_letter_events()),
        "dead_letters_list_unattributed_json",
        &["dead-letters", "list", "--json"],
        &[],
    );
}

/// A dead letter the advisory watch wrote because the broker said the
/// trigger stream no longer held the trigger's message (#1066), shaped as
/// the watch writes it: under the system sentinel, with an empty subject,
/// no payload and no trigger id, and `unattributed` saying why, with when
/// the watch read the stream and when the advisory was emitted, and its
/// kind. It used to carry no reason, so it listed as a bare `system` row.
/// A fixture of its own, so the listings above are untouched.
fn aged_out_dead_letter_events() -> Vec<Event> {
    vec![
        dead_letter_event(
            AgentId::SYSTEM_STR,
            4,
            None,
            "advisory",
            serde_json::Value::Null,
            26,
            BASE_MS,
        )
        .annotate(
            fq_runtime::dead_letter::DEAD_LETTER_SUBJECT_KEY,
            serde_json::json!(""),
        )
        .annotate(
            fq_runtime::dead_letter::DEAD_LETTER_UNATTRIBUTED_KEY,
            serde_json::json!(
                "the broker answered that the trigger stream held no message at this sequence \
                 when the watch last read it, at 2026-01-02T03:04:05Z, for an advisory emitted at \
                 2026-01-02T03:04:01Z: the stream keeps a message 24h after its publish, so it \
                 most likely aged out, or was deleted sooner; the broker answers the same for a \
                 message it cannot load"
            ),
        )
        .annotate(
            fq_runtime::dead_letter::DEAD_LETTER_UNATTRIBUTED_KIND_KEY,
            serde_json::json!("message_gone"),
        ),
    ]
}

#[test]
fn golden_dead_letters_list_aged_out_human() {
    check_golden_on(
        EdgeFixture::start_with_events(aged_out_dead_letter_events()),
        "dead_letters_list_aged_out_human",
        &["dead-letters", "list"],
        &[],
    );
}

#[test]
fn golden_dead_letters_list_aged_out_json() {
    check_golden_on(
        EdgeFixture::start_with_events(aged_out_dead_letter_events()),
        "dead_letters_list_aged_out_json",
        &["dead-letters", "list", "--json"],
        &[],
    );
}

/// The narrowing the verb offers, now applied at the log rather than
/// after the fact — and the proof that it is applied at all: the
/// fixture's dead letters belong to `researcher`, so `--agent fixer`
/// must come back empty rather than listing them.
///
/// Not a golden, because "no dead letters" is one line that two very
/// different bugs produce (a filter that excludes everything, and a
/// read that found nothing); the positive case above is the oracle,
/// and this is the discrimination it needs beside it.
#[test]
fn the_agent_filter_narrows_the_listing() {
    let fixture = EdgeFixture::start_with_events(dead_letter_events());

    let (exit, stdout, stderr) =
        fixture.run_fq(&["dead-letters", "list", "--agent", AGENT_RESEARCHER]);
    assert_eq!(exit, Some(0), "stderr:\n{stderr}");
    assert!(
        stdout.contains("2 dead-lettered trigger(s)"),
        "the agent's own dead letters still list; got:\n{stdout}"
    );

    let (exit, stdout, stderr) = fixture.run_fq(&["dead-letters", "list", "--agent", AGENT_FIXER]);
    assert_eq!(exit, Some(0), "stderr:\n{stderr}");
    assert_eq!(
        stdout, "No dead-lettered triggers.\n",
        "another agent's listing must be empty; got:\n{stdout}"
    );
}

// ------------------------------------------------------------------
// The requeue goldens (plan Phase 4, verb 8).
//
// They moved here from `golden_commands.rs`, which drives `fq` against
// a broker with no daemon — the arrangement this flip retires. Unlike
// the other moved goldens the FILES CHANGED, because a receipt names
// atoms and carries no state (D3): the old lines printed the fresh
// trigger's sequence on the trigger stream, which was never an
// identity and is not something the command hands back any more. What
// stands in its place is the requeued trigger's own name, and the name
// of the trigger it re-ran — both of which resolve through
// `trigger.get`.
//
// A daemon is now required rather than merely tolerated, and it does
// change the world here in a way worth naming: the requeue publishes a
// real trigger, the fixture's registry is empty, so the daemon's
// dispatcher will eventually dead-letter it. That happens after the
// verb has printed and touches nothing these goldens pin.
// ------------------------------------------------------------------

/// The requeue goldens' harness: a private fixture (this MUTATES), and
/// UUID redaction with the *original* trigger kept byte-exact — the
/// requeued trigger's id is minted per run, the one it came from is the
/// fixture's, and holding one fixed is what proves the newest dead
/// letter was the one selected.
fn check_golden_requeue(name: &str, args: &[&str]) {
    let fixture = EdgeFixture::start_with_events(dead_letter_events());
    let (exit, stdout, stderr) = fixture.run_fq(args);
    assert_eq!(
        exit,
        Some(0),
        "fq {args:?} over the edge should exit 0; stderr:\n{stderr}"
    );
    let keep = fixed_uuid(DEAD_LETTER_TRIGGER_NEWER).to_string();
    let actual = redact_uuids(&redact(&stdout, &[]), &[&keep]);
    compare_golden(name, &actual);
}

#[test]
fn golden_dead_letters_requeue_human() {
    check_golden_requeue(
        "dead_letters_requeue_human",
        &["dead-letters", "requeue", AGENT_RESEARCHER],
    );
}

#[test]
fn golden_dead_letters_requeue_json() {
    check_golden_requeue(
        "dead_letters_requeue_json",
        &["dead-letters", "requeue", AGENT_RESEARCHER, "--json"],
    );
}

/// **Requeueing the same dead letter twice is refused, and the refusal
/// names what the first call made.** This is the guarantee the verb
/// exists to give, seen from where an operator sees it: a non-zero
/// exit and a message carrying an id they can act on.
///
/// Not a golden: the ids differ per run, and a golden of a redacted
/// error would assert the sentence rather than the property. What
/// matters is that the *second* answer names the *first* answer's
/// trigger, which needs both outputs in hand.
#[test]
fn requeueing_twice_is_refused_and_names_the_first_trigger() {
    let fixture = EdgeFixture::start_with_events(dead_letter_events());

    let (exit, stdout, stderr) = fixture.run_fq(&[
        "dead-letters",
        "requeue",
        AGENT_RESEARCHER,
        "--trigger-seq",
        "12",
        "--json",
    ]);
    assert_eq!(
        exit,
        Some(0),
        "the first requeue succeeds; stderr:\n{stderr}"
    );
    let first: serde_json::Value = serde_json::from_str(&stdout).expect("json output");
    let minted = first["trigger_id"]
        .as_str()
        .expect("a trigger id")
        .to_string();
    assert_eq!(
        first["requeued_from"].as_str(),
        Some(fixed_uuid(DEAD_LETTER_TRIGGER_NEWER).to_string().as_str()),
        "the requeued trigger names the dead letter's own trigger; got:\n{stdout}"
    );

    let (exit, stdout, stderr) = fixture.run_fq(&[
        "dead-letters",
        "requeue",
        AGENT_RESEARCHER,
        "--trigger-seq",
        "12",
    ]);
    assert_ne!(
        exit,
        Some(0),
        "the second requeue must fail; stdout:\n{stdout}"
    );
    assert!(
        stderr.contains(&minted),
        "the refusal must name the trigger the first call made ({minted}); got:\n{stderr}"
    );
    assert!(
        stderr.contains("in flight or landed"),
        "and say why it refused; got:\n{stderr}"
    );
}

// ------------------------------------------------------------------
// The requeue refusals (#1059): requeue takes the verdict itself.
//
// Before anything is reserved or published, the daemon asks the records
// the dead-letter watch asks. These goldens pin what an operator reads
// when it refuses, from fixtures of their own, so the requeue goldens
// above stay as they were: the fixture's two dead letters are dated in
// January, before the trigger stream the fixture's broker created, so
// neither has a claim of this stream to consult, and neither is marked,
// so both are requeued exactly as before.
//
// A refusal is an error, and an error goes to stderr whatever the output
// mode (`fq_main`), so the `--json` golden pins the same text and the
// harness asserts stdout is empty in both.
// ------------------------------------------------------------------

/// The unchecked dead letter of the listing's fixture, written once the
/// fixture's broker has created its trigger stream rather than in January:
/// so it is that stream's, and what makes it "cannot tell" is the case an
/// operator meets, a dead letter marked `start_unchecked` whose claim is no
/// longer there to consult. The fixture has no claim at its sequence.
fn unchecked_dead_letter_fixture_now() -> EdgeFixture {
    let fixture = EdgeFixture::start();
    fixture.publish(
        &unchecked_dead_letter_events()
            .into_iter()
            .map(|mut event| {
                event.envelope.timestamp = chrono::Utc::now();
                event
            })
            .collect::<Vec<_>>(),
    );
    fixture
}

/// A dead letter whose trigger's run has a start on record: written once
/// the fixture's broker has created its trigger stream, at a sequence of
/// that stream whose claim is marked durably started and names
/// [`INV_STARTED`].
fn started_dead_letter_fixture() -> EdgeFixture {
    let fixture = EdgeFixture::start();
    fixture.publish(&[dead_letter_event(
        AGENT_RESEARCHER,
        14,
        Some(fixed_uuid(DEAD_LETTER_TRIGGER_STARTED)),
        "advisory",
        serde_json::json!({"n": 4}),
        26,
        chrono::Utc::now().timestamp_millis(),
    )]);
    tokio::runtime::Runtime::new()
        .expect("claim runtime")
        .block_on(async {
            let stream_epoch = fq_runtime::EventBus::connect(fixture.broker.url())
                .await
                .expect("connect the fixture broker")
                .trigger_stream_epoch();
            let cp = ControlPlaneStore::open(
                &fq_runtime::db::RuntimeDbPaths::under(fixture.dir.path()).control_plane,
            )
            .await
            .expect("open control plane");
            let key = TriggerKey {
                stream: TRIGGER_STREAM_NAME,
                stream_epoch,
                stream_seq: 14,
            };
            cp.claim_trigger(
                key,
                "worker-alpha",
                INV_STARTED,
                chrono::Utc::now().timestamp_millis(),
            )
            .await
            .expect("claim");
            cp.mark_trigger_started(key, INV_STARTED)
                .await
                .expect("mark started");
        });
    fixture
}

/// A requeue the daemon refuses: exit 1, nothing on stdout, and the
/// refusal on stderr compared with the golden. Returns it.
fn check_golden_requeue_refused(fixture: &EdgeFixture, name: &str, args: &[&str]) -> String {
    let (exit, stdout, stderr) = fixture.run_fq(args);
    assert_eq!(
        exit,
        Some(1),
        "fq {args:?} must be refused; stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        stdout, "",
        "a refusal writes nothing to stdout, `--json` or not"
    );
    compare_golden(name, &stderr);
    stderr
}

/// The default selection meets an unchecked dead letter whose claim is
/// gone: refused, saying which dead letter it took and why it cannot
/// tell, naming the run to check and the override.
#[test]
fn golden_dead_letters_requeue_unchecked_refused_human() {
    let fixture = unchecked_dead_letter_fixture_now();
    check_golden_requeue_refused(
        &fixture,
        "dead_letters_requeue_unchecked_refused_human",
        &["dead-letters", "requeue", AGENT_RESEARCHER],
    );
}

#[test]
fn golden_dead_letters_requeue_unchecked_refused_json() {
    let fixture = unchecked_dead_letter_fixture_now();
    check_golden_requeue_refused(
        &fixture,
        "dead_letters_requeue_unchecked_refused_json",
        &["dead-letters", "requeue", AGENT_RESEARCHER, "--json"],
    );
}

/// The override, given once the run is checked, lets the same dead
/// letter through: the requeue the golden above refused, named by its
/// sequence as the refusal's command names it, since the override is a
/// word about one dead letter's run.
#[test]
fn the_override_lets_an_unchecked_dead_letter_through() {
    let fixture = unchecked_dead_letter_fixture_now();
    let (exit, stdout, stderr) = fixture.run_fq(&[
        "dead-letters",
        "requeue",
        AGENT_RESEARCHER,
        "--trigger-seq",
        "13",
        "--checked-not-started",
        "--json",
    ]);
    assert_eq!(exit, Some(0), "stderr:\n{stderr}");
    let requeued: serde_json::Value = serde_json::from_str(&stdout).expect("json output");
    assert_eq!(
        requeued["requeued_from"].as_str(),
        Some(
            fixed_uuid(DEAD_LETTER_TRIGGER_UNCHECKED)
                .to_string()
                .as_str()
        ),
        "got:\n{stdout}"
    );
}

/// A dead letter whose trigger's run has a start on record, selected by
/// its sequence: refused, naming the run.
#[test]
fn golden_dead_letters_requeue_started_refused_human() {
    check_golden_requeue_refused(
        &started_dead_letter_fixture(),
        "dead_letters_requeue_started_refused_human",
        &[
            "dead-letters",
            "requeue",
            AGENT_RESEARCHER,
            "--trigger-seq",
            "14",
        ],
    );
}

#[test]
fn golden_dead_letters_requeue_started_refused_json() {
    check_golden_requeue_refused(
        &started_dead_letter_fixture(),
        "dead_letters_requeue_started_refused_json",
        &[
            "dead-letters",
            "requeue",
            AGENT_RESEARCHER,
            "--trigger-seq",
            "14",
            "--json",
        ],
    );
}

/// **The override does not get past a start on record**: the same
/// refusal, word for word, with `--checked-not-started` as without.
#[test]
fn the_override_does_not_pass_a_start_on_record() {
    let fixture = started_dead_letter_fixture();
    let args = [
        "dead-letters",
        "requeue",
        AGENT_RESEARCHER,
        "--trigger-seq",
        "14",
    ];
    let (exit, _, without) = fixture.run_fq(&args);
    assert_eq!(exit, Some(1), "stderr:\n{without}");
    let (exit, stdout, with) = fixture.run_fq(&[&args[..], &["--checked-not-started"]].concat());
    assert_eq!(exit, Some(1), "stdout:\n{stdout}\nstderr:\n{with}");
    assert_eq!(with, without);
    assert!(with.contains(INV_STARTED), "got:\n{with}");
}

/// `--limit` is the atom's, not the renderer's: asking for one row
/// must return the NEWEST one, because the listing leads with it. A
/// limit applied to the wrong end of the scan would still print one
/// row, and would print the wrong one.
#[test]
fn a_limit_keeps_the_newest_rows() {
    let fixture = EdgeFixture::start_with_events(dead_letter_events());
    let (exit, stdout, stderr) = fixture.run_fq(&["dead-letters", "list", "--limit", "1"]);
    assert_eq!(exit, Some(0), "stderr:\n{stderr}");
    assert!(
        stdout.contains("1 dead-lettered trigger(s)") && stdout.contains("seq=12 via advisory"),
        "one row, and it is the newest; got:\n{stdout}"
    );
    assert!(
        !stdout.contains("seq=11"),
        "the older dead letter must not survive the limit; got:\n{stdout}"
    );
}

/// The client binary. `CARGO_BIN_EXE_*` only names binaries of the
/// package the test lives in, and `fq` is `fq-cli`'s — but both land in
/// the same target directory, so the daemon's own path names it.
#[allow(dead_code)]
fn fq_client_binary() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_BIN_EXE_fqd")).with_file_name("fq")
}
