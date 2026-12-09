//! The R1/R6 trace oracle (reducer verification plan, slice 1).
//!
//! [`check_invocation_trace`] states the canonical-sequence claim as
//! a pure predicate over one invocation's captured events: the trace
//! is `triggered`, then complete LLM triples
//! (`llm.request → llm.dispatched →` exactly one of `llm.response` /
//! `llm.failure`) and tool spans
//! (`tool.call → [nested LLM triples]* → tool.dispatched →
//! tool.result`, where the nested triples are server-initiated
//! sampling/evaluator calls made while the tool executes), ending in
//! **exactly one** terminal (`completed` / `failed`) followed by at
//! least one `invocation.archived` (sweeper republishes and
//! control-plane acks are tolerated after it). Synthetic tool errors
//! are a degenerate span: a lone error `tool.result` with no
//! call/dispatched pair, exactly as the runner emits them.
//!
//! Envelope invariants are checked alongside the grammar: every
//! event carries the same invocation id, and every
//! `parent_event_id` refers to an earlier event in the trace (the
//! runner's publish chain).
//!
//! The oracle describes a *normal, completed* run — recovery-era
//! events (`invocation.ambiguous`, operator recoveries) are
//! violations here; recovery scenarios get their own predicates when
//! the fault DST lands (slices 4–5). All violations are collected
//! rather than failing fast, so a broken trace reports everything
//! wrong with it at once.

use std::fmt;

use uuid::Uuid;

use crate::events::{Event, EventPayload, LlmCallOrigin, TaskStatus};

/// One way a trace failed the canonical-sequence claim.
#[derive(Debug)]
pub struct TraceViolation {
    /// Index into the checked slice (usize::MAX for end-of-trace
    /// violations such as a missing terminal).
    pub index: usize,
    pub message: String,
}

impl fmt::Display for TraceViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.index == usize::MAX {
            write!(f, "at end of trace: {}", self.message)
        } else {
            write!(f, "at event {}: {}", self.index, self.message)
        }
    }
}

/// Where the grammar automaton is within one invocation's trace.
enum State {
    /// Nothing seen yet; only `triggered` is legal.
    Start,
    /// A resumed run's first event: anything legal between actions, or an
    /// event published again from its WAL row: the `llm.failure` of the
    /// call the crashed incarnation failed on (issue 1108), or the
    /// `llm.response` of its last call, whose publish the stop may have
    /// lost (issue 1168).
    ResumeStart,
    /// After that reproduced `llm.failure`: only the run's `failed`.
    ReproducedFailure,
    /// Between actions.
    Idle,
    /// Inside an agent-turn LLM triple.
    Llm { dispatched: bool },
    /// Inside a tool span; `llm` tracks a nested sampling/evaluator
    /// triple issued while the tool executes.
    Tool { dispatched: bool, llm: Option<bool> },
    /// Terminal seen; `archived` counts `invocation.archived`.
    Terminal { archived: usize },
}

/// Check one invocation's captured events against the canonical
/// sequence (claim R1) and the exactly-one-terminal /
/// archived-at-end shape (R6's trace footprint). Pure; NATS-free.
pub fn check_invocation_trace(events: &[Event]) -> Result<(), Vec<TraceViolation>> {
    check_with(events, State::Start, true)
}

/// Prefix mode (R1-under-faults, slice 5): a crashed run's captured
/// events must be a *prefix* of a canonical trace — grammar breaks
/// mid-trace are still violations, but the trace may end anywhere
/// (mid-span, after a terminal with the archived publish lost, or
/// even empty when the crash hit the `triggered` publish itself).
pub fn check_invocation_trace_prefix(events: &[Event]) -> Result<(), Vec<TraceViolation>> {
    if events.is_empty() {
        return Ok(());
    }
    check_with(events, State::Start, false)
}

/// Resume mode (slice 5): a resumed run starts a fresh chain with no
/// `triggered` re-publish — the trace begins mid-invocation (between
/// actions) and must still run to exactly one terminal followed by
/// `invocation.archived`.
///
/// Two resumes do not start between actions. The reproduction of a
/// failure whose ending was lost opens with the failed call's own
/// `llm.failure`, republished from its WAL row with its original
/// envelope, so its `parent_event_id` names the crashed incarnation's
/// `llm.dispatched`, outside this trace; only the run's `failed` may
/// follow it (issue 1108). A resume whose last call's `llm.response` may
/// have been lost opens with that event, republished the same way, and
/// the run goes on from between actions (issue 1168); so does one whose
/// last call was a failed sampling or elicitation call, opening with that
/// call's `llm.failure`, which ends no run (issue 1167).
pub fn check_resume_trace(events: &[Event]) -> Result<(), Vec<TraceViolation>> {
    check_with(events, State::ResumeStart, true)
}

/// Resume-prefix mode (slice 7): a resumed run that itself crashed —
/// headless like a resume trace, truncatable like a prefix.
pub fn check_resume_trace_prefix(events: &[Event]) -> Result<(), Vec<TraceViolation>> {
    if events.is_empty() {
        return Ok(());
    }
    check_with(events, State::ResumeStart, false)
}

fn check_with(
    events: &[Event],
    start_state: State,
    require_complete: bool,
) -> Result<(), Vec<TraceViolation>> {
    let mut violations: Vec<TraceViolation> = Vec::new();
    let mut push =
        |index: usize, message: String| violations.push(TraceViolation { index, message });

    if events.is_empty() {
        push(usize::MAX, "empty trace".to_string());
        return Err(violations);
    }

    let invocation_id = events[0].envelope.invocation_id;
    let mut seen_ids: Vec<Uuid> = Vec::with_capacity(events.len());
    let mut state = start_state;

    for (i, event) in events.iter().enumerate() {
        // A resume that does not open on an event published again starts
        // between actions.
        let reproduced = matches!(state, State::ResumeStart)
            && matches!(
                event.payload,
                EventPayload::LlmFailure(_) | EventPayload::LlmResponse(_)
            );
        if matches!(state, State::ResumeStart) && !reproduced {
            state = State::Idle;
        }
        // -- Envelope invariants.
        if event.envelope.invocation_id != invocation_id {
            push(
                i,
                format!(
                    "invocation id {} differs from the trace's {}",
                    event.envelope.invocation_id, invocation_id
                ),
            );
        }
        // The event published again keeps its original parent, in the
        // crashed incarnation's chain.
        if let Some(parent) = event.envelope.parent_event_id
            && !reproduced
            && !seen_ids.contains(&parent)
        {
            push(
                i,
                format!("parent_event_id {parent} does not refer to an earlier event"),
            );
        }
        seen_ids.push(event.envelope.event_id);

        // -- Grammar.
        let payload = &event.payload;
        state = match state {
            // MCP server logs are ambient fire-and-forget events —
            // legal at any point while the invocation is live.
            State::Start
                if !matches!(payload, EventPayload::Triggered(_))
                    && matches!(payload, EventPayload::McpServerLog(_)) =>
            {
                push(i, "mcp_server_log before triggered".to_string());
                State::Start
            }
            state @ (State::Idle | State::Llm { .. } | State::Tool { .. })
                if matches!(payload, EventPayload::McpServerLog(_)) =>
            {
                state
            }
            State::Start => match payload {
                EventPayload::Triggered(_) => State::Idle,
                other => {
                    push(
                        i,
                        format!("trace must start with triggered, got {}", kind(other)),
                    );
                    State::Idle
                }
            },
            // Only an event published again reaches here (see above). After
            // a lost `llm.response`, or a sampling or elicitation call's lost
            // `llm.failure`, the run goes on, between actions.
            State::ResumeStart => match payload {
                EventPayload::LlmFailure(failure) if failure.origin == LlmCallOrigin::AgentTurn => {
                    State::ReproducedFailure
                }
                _ => State::Idle,
            },
            State::ReproducedFailure => match payload {
                EventPayload::Failed(_) => State::Terminal { archived: 0 },
                other => {
                    push(
                        i,
                        format!(
                            "unexpected {} after a reproduced llm.failure: only the run's \
                             failed may follow it",
                            kind(other)
                        ),
                    );
                    State::ReproducedFailure
                }
            },
            State::Idle => match payload {
                // Host notices are injected at step boundaries only, so
                // between-actions is the one legal position (#155).
                EventPayload::HostNotice(_) => State::Idle,
                // A deferral (#278) follows the rate-limited call's
                // `llm.failure` — the call is closed, the invocation is
                // between actions — and the resumed incarnation carries
                // on from the same state with a fresh `llm.request`.
                EventPayload::InvocationDeferred(_) => State::Idle,
                EventPayload::LlmRequest(_) => State::Llm { dispatched: false },
                EventPayload::ToolCall(_) => State::Tool {
                    dispatched: false,
                    llm: None,
                },
                // Synthetic tool errors are published as a lone error
                // result with no call/dispatched pair.
                EventPayload::ToolResult(r) if r.is_error => State::Idle,
                EventPayload::Completed(_) | EventPayload::Failed(_) => {
                    State::Terminal { archived: 0 }
                }
                other => {
                    push(i, format!("unexpected {} between actions", kind(other)));
                    State::Idle
                }
            },
            State::Llm { dispatched } => match (payload, dispatched) {
                (EventPayload::LlmDispatched(_), false) => State::Llm { dispatched: true },
                // Either terminal closes the triple, and only one of
                // them may (#447). Leaving `llm.failure` out of the
                // grammar is what let the missing event survive: the
                // oracle is where this invariant is enforced, so an
                // unpublished failure has to read as a violation here.
                (EventPayload::LlmResponse(_) | EventPayload::LlmFailure(_), true) => State::Idle,
                // No truncation arm here, deliberately. A terminal used
                // to be allowed to cut an in-flight triple short,
                // because the invocation-failing LLM error published
                // nothing of its own — which is exactly how the missing
                // outcome hid from the oracle for as long as it did.
                // Now that the call has its own terminal, a `failed`
                // arriving mid-triple means one is missing.
                (other, _) => {
                    push(
                        i,
                        format!(
                            "unexpected {} inside an LLM triple (dispatched={dispatched})",
                            kind(other)
                        ),
                    );
                    State::Llm { dispatched }
                }
            },
            State::Tool { dispatched, llm } => match (payload, dispatched, llm) {
                (EventPayload::LlmRequest(_), false, None) => State::Tool {
                    dispatched,
                    llm: Some(false),
                },
                (EventPayload::LlmDispatched(_), false, Some(false)) => State::Tool {
                    dispatched,
                    llm: Some(true),
                },
                // A nested sampling/evaluator call may fail without
                // ending the tool span — ADR-0018: the failure is the
                // server's, not the agent's.
                (EventPayload::LlmResponse(_) | EventPayload::LlmFailure(_), false, Some(true)) => {
                    State::Tool {
                        dispatched,
                        llm: None,
                    }
                }
                (EventPayload::ToolDispatched(_), false, None) => State::Tool {
                    dispatched: true,
                    llm: None,
                },
                (EventPayload::ToolResult(_), true, None) => State::Idle,
                (EventPayload::Completed(_) | EventPayload::Failed(_), _, _) => {
                    State::Terminal { archived: 0 }
                }
                (other, _, _) => {
                    push(
                        i,
                        format!(
                            "unexpected {} inside a tool span (dispatched={dispatched}, \
                             nested llm={llm:?})",
                            kind(other)
                        ),
                    );
                    State::Tool { dispatched, llm }
                }
            },
            State::Terminal { archived } => match payload {
                EventPayload::InvocationArchived(_) => State::Terminal {
                    archived: archived + 1,
                },
                // Control-plane ack; may interleave with sweeper
                // republishes after the terminal.
                EventPayload::InvocationArchiveAcked(_) => State::Terminal { archived },
                EventPayload::Completed(_) | EventPayload::Failed(_) => {
                    push(i, "second terminal event in one invocation".to_string());
                    State::Terminal { archived }
                }
                other => {
                    push(
                        i,
                        format!("unexpected {} after the terminal event", kind(other)),
                    );
                    State::Terminal { archived }
                }
            },
        };
    }

    if require_complete {
        match state {
            State::Terminal { archived: 0 } => push(
                usize::MAX,
                "terminal event was never followed by invocation.archived".to_string(),
            ),
            State::Terminal { .. } => {}
            _ => push(
                usize::MAX,
                "trace ended without a terminal (completed/failed) event".to_string(),
            ),
        }
    }

    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

/// Panic with every violation formatted — the test-friendly wrapper.
pub fn assert_valid_trace(events: &[Event]) {
    if let Err(violations) = check_invocation_trace(events) {
        let lines: Vec<String> = violations.iter().map(|v| format!("  - {v}")).collect();
        panic!(
            "trace violates the canonical sequence ({} violation(s)):\n{}",
            lines.len(),
            lines.join("\n")
        );
    }
}

/// Concurrent-trace oracle (parallel-workers Phase 2): partition the
/// interleaved sink by invocation id and validate each arc with the
/// **unchanged** single-invocation grammar, plus the cross-invocation
/// invariants:
///
/// - every arc has a `Triggered` root (no orphan events — E3);
/// - at no point are more than `bound` invocations simultaneously in
///   flight (D1). The sim clock is a global monotonic counter, so sink
///   order *is* the interleaving record: an invocation is "in flight"
///   between its first and last event, and the gauge is the maximum
///   number of open intervals at any event index.
///
/// `check_arc` is the per-arc grammar: [`check_invocation_trace`] when
/// every invocation ran to a terminal, [`check_invocation_trace_prefix`]
/// when some are suspended/crashed mid-trace.
fn check_concurrent_with(
    events: &[Event],
    bound: usize,
    check_arc: fn(&[Event]) -> Result<(), Vec<TraceViolation>>,
) -> Result<(), Vec<TraceViolation>> {
    let mut violations: Vec<TraceViolation> = Vec::new();
    if events.is_empty() {
        violations.push(TraceViolation {
            index: usize::MAX,
            message: "empty concurrent trace".to_string(),
        });
        return Err(violations);
    }

    // Partition by invocation id, preserving global order within each
    // arc and remembering each arc's first/last global index.
    let mut arcs: Vec<(Uuid, Vec<Event>, usize, usize)> = Vec::new();
    for (i, event) in events.iter().enumerate() {
        let id = event.envelope.invocation_id;
        match arcs.iter_mut().find(|(arc_id, ..)| *arc_id == id) {
            Some((_, arc, _, last)) => {
                arc.push(event.clone());
                *last = i;
            }
            None => arcs.push((id, vec![event.clone()], i, i)),
        }
    }

    for (id, arc, ..) in &arcs {
        if !matches!(arc[0].payload, EventPayload::Triggered(_)) {
            violations.push(TraceViolation {
                index: usize::MAX,
                message: format!("invocation {id}: arc does not start with Triggered"),
            });
        }
        if let Err(arc_violations) = check_arc(arc) {
            violations.extend(arc_violations.into_iter().map(|v| TraceViolation {
                index: v.index,
                message: format!("invocation {id}: {}", v.message),
            }));
        }
    }

    // D1: the overlap gauge, computed from the trace itself.
    let mut max_overlap = 0usize;
    for i in 0..events.len() {
        let open = arcs
            .iter()
            .filter(|(_, _, first, last)| *first <= i && i <= *last)
            .count();
        max_overlap = max_overlap.max(open);
    }
    if max_overlap > bound {
        violations.push(TraceViolation {
            index: usize::MAX,
            message: format!(
                "{max_overlap} invocations were in flight at once; the bound is {bound}"
            ),
        });
    }

    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

/// Every arc ran to a terminal — the happy-path concurrent oracle.
pub fn check_concurrent_trace(events: &[Event], bound: usize) -> Result<(), Vec<TraceViolation>> {
    check_concurrent_with(events, bound, check_invocation_trace)
}

/// Arcs may be prefixes — for traces captured mid-drain or mid-crash.
pub fn check_concurrent_trace_prefix(
    events: &[Event],
    bound: usize,
) -> Result<(), Vec<TraceViolation>> {
    check_concurrent_with(events, bound, check_invocation_trace_prefix)
}

/// Panic-with-details wrapper for [`check_concurrent_trace`].
pub fn assert_valid_concurrent_trace(events: &[Event], bound: usize) {
    if let Err(violations) = check_concurrent_trace(events, bound) {
        let lines: Vec<String> = violations.iter().map(|v| format!("  - {v}")).collect();
        panic!(
            "concurrent trace violates the canonical sequence ({} violation(s)):\n{}",
            lines.len(),
            lines.join("\n")
        );
    }
}

/// Panic-with-details wrapper for [`check_concurrent_trace_prefix`].
pub fn assert_valid_concurrent_trace_prefix(events: &[Event], bound: usize) {
    if let Err(violations) = check_concurrent_trace_prefix(events, bound) {
        let lines: Vec<String> = violations.iter().map(|v| format!("  - {v}")).collect();
        panic!(
            "concurrent trace (prefix mode) violates the canonical sequence ({} violation(s)):\n{}",
            lines.len(),
            lines.join("\n")
        );
    }
}

fn kind(payload: &EventPayload) -> &'static str {
    super::events::event_kind_of(payload)
}

/// The observational projection of a trace (reducer verification
/// plan, R4): per event, its kind plus the payload with volatile
/// fields masked — per-run and per-call UUIDs, measured durations, and
/// clock stamps whose values depend on *when* work ran rather than
/// *what* ran. Everything else (messages, tool parameters and outputs,
/// stop reasons, token usage, totals, the final state blob) is load-
/// bearing and kept. Two runs are observationally equivalent iff
/// their projections are equal.
///
/// `trigger_id` is masked for the same reason `call_id` is: it names
/// *this* trigger, and two runs of the same script are two different
/// triggers. That the id is present and stable *within* a run is a
/// property of the trigger path, checked there — not something a
/// cross-run equivalence could ever assert.
///
/// The comparison is **modulo host notices** (#155): once producers
/// exist, a resumed trace legitimately differs from its uninterrupted
/// reference by exactly the injected notices. `host_notice` events are
/// dropped, and sentinel-prefixed user messages are removed from every
/// messages array before comparing.
pub fn observational_trace(events: &[Event]) -> Vec<serde_json::Value> {
    const VOLATILE_KEYS: &[&str] = &[
        "call_id",
        "trigger_id",
        "duration_ms",
        "total_duration_ms",
        "started_at_ms",
        "terminal_at_ms",
    ];

    /// A serialized [`crate::events::Message`] carrying a host notice:
    /// a user turn whose text starts with the fixed sentinel.
    ///
    /// Reads `kind`/`text` because schema v3 made `Message` an enum over
    /// turn kinds (ADR-0034) — the pre-v3 shape was `role`/`content`.
    /// This matcher is why the equivalence comparison is *modulo* host
    /// notices, so a stale field name here silently reintroduces them
    /// into the diff rather than failing loudly.
    fn is_host_notice_message(value: &serde_json::Value) -> bool {
        let Some(map) = value.as_object() else {
            return false;
        };
        map.get("kind").and_then(|kind| kind.as_str()) == Some("user")
            && map
                .get("text")
                .and_then(|text| text.as_str())
                .is_some_and(|text| text.starts_with(crate::events::HOST_NOTICE_SENTINEL))
    }

    fn strip(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(map) => {
                for key in VOLATILE_KEYS {
                    map.remove(*key);
                }
                for child in map.values_mut() {
                    strip(child);
                }
            }
            serde_json::Value::Array(items) => {
                items.retain(|item| !is_host_notice_message(item));
                for child in items.iter_mut() {
                    strip(child);
                }
            }
            _ => {}
        }
    }

    events
        .iter()
        .filter(|event| !matches!(event.payload, EventPayload::HostNotice(_)))
        .map(|event| {
            let mut value = serde_json::to_value(&event.payload).expect("event payload serialises");
            // The final state blob is the serialized reducer state (JSON
            // bytes); injected notices live inside its persisted
            // conversation, so the modulo-host-notices comparison must
            // reach through it. It is read from the payload's bytes, not
            // from the wire's encoding of them (base64 text since #981),
            // and compared in its parsed form; a blob that isn't JSON (a
            // foreign reducer) is kept as it is written.
            if let EventPayload::InvocationArchived(archived) = &event.payload
                && let Ok(state) =
                    serde_json::from_slice::<serde_json::Value>(&archived.final_state_blob)
            {
                value["payload"]["final_state_blob"] = state;
            }
            strip(&mut value);
            value
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::agent::AgentId;
    use crate::events::{
        CompletedPayload, EventPayload, FailedPayload, FailureKind, FailurePhase, InvocationTotals,
        LlmDispatchedPayload, LlmRequestPayload, LlmResponsePayload, StopReason, TokenUsage,
        ToolCallId, ToolCallPayload, ToolDispatchedPayload, ToolResultPayload,
    };

    /// Builds chained events the way `publish_chained` does.
    struct Trace {
        agent_id: AgentId,
        invocation_id: Uuid,
        cursor: Option<Uuid>,
        events: Vec<Event>,
    }

    impl Trace {
        fn new() -> Self {
            Self {
                agent_id: AgentId::new("oracle-test").unwrap(),
                invocation_id: Uuid::now_v7(),
                cursor: None,
                events: Vec::new(),
            }
        }

        fn push(&mut self, payload: EventPayload) -> &mut Self {
            let mut event = Event::new(self.agent_id.clone(), self.invocation_id, payload);
            event.envelope.parent_event_id = self.cursor;
            self.cursor = Some(event.envelope.event_id);
            self.events.push(event);
            self
        }
    }

    fn triggered() -> EventPayload {
        EventPayload::Triggered(
            serde_json::from_value(json!({
                "trigger_source": "manual",
                "trigger_subject": null,
                "trigger_payload": null,
                "config_snapshot": {
                    "name": "oracle-test",
                    "model": "claude-test",
                    "system_prompt": "s",
                    "tools": [],
                    "sandbox": {},
                    "budget": null
                }
            }))
            .expect("triggered payload"),
        )
    }

    fn llm_request() -> EventPayload {
        EventPayload::LlmRequest(LlmRequestPayload {
            call_id: Uuid::now_v7(),
            model: "claude-test".to_string(),
            messages: vec![],
            tools_available: vec![],
            request_params: crate::events::RequestParams {
                effort: None,
                temperature: None,
                max_tokens: None,
            },
            origin: Default::default(),
        })
    }

    fn llm_request_with(messages: Vec<crate::events::Message>) -> EventPayload {
        EventPayload::LlmRequest(LlmRequestPayload {
            call_id: Uuid::now_v7(),
            model: "claude-test".to_string(),
            messages,
            tools_available: vec![],
            request_params: crate::events::RequestParams {
                effort: None,
                temperature: None,
                max_tokens: None,
            },
            origin: Default::default(),
        })
    }

    fn user_message(content: &str) -> crate::events::Message {
        crate::events::Message::user(content.to_string())
    }

    fn host_notice() -> EventPayload {
        EventPayload::HostNotice(crate::events::HostNoticePayload {
            kind: "resume".to_string(),
            body: "<host-notice>resumed</host-notice>".to_string(),
        })
    }

    fn llm_dispatched() -> EventPayload {
        EventPayload::LlmDispatched(LlmDispatchedPayload {
            call_id: Uuid::now_v7(),
            model: "claude-test".to_string(),
        })
    }

    fn llm_response() -> EventPayload {
        EventPayload::LlmResponse(LlmResponsePayload {
            round: 0,
            call_id: Uuid::now_v7(),
            parts: vec![crate::events::AssistantPart::Text {
                text: "ok".to_string(),
            }],
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
            origin: Default::default(),
            parts_withheld: None,
        })
    }

    fn tool_call() -> EventPayload {
        EventPayload::ToolCall(ToolCallPayload {
            round: 0,
            tool_call_id: ToolCallId::new("t1").unwrap(),
            tool_name: "echo".to_string(),
            parameters: json!({}),
        })
    }

    fn tool_dispatched() -> EventPayload {
        EventPayload::ToolDispatched(ToolDispatchedPayload {
            tool_call_id: ToolCallId::new("t1").unwrap(),
            tool_name: "echo".to_string(),
        })
    }

    fn tool_result(is_error: bool) -> EventPayload {
        EventPayload::ToolResult(ToolResultPayload {
            round: 0,
            tool_name: String::new(),
            tool_call_id: ToolCallId::new("t1").unwrap(),
            output: "out".to_string(),
            is_error,
            error_kind: None,
            duration_ms: 1,
        })
    }

    fn completed() -> EventPayload {
        EventPayload::Completed(CompletedPayload {
            task_status: TaskStatus::default(),
            result_summary: None,
            total_llm_calls: 1,
            total_tool_calls: 0,
            total_cost: 0.0,
            total_duration_ms: 1,
        })
    }

    fn failed() -> EventPayload {
        EventPayload::Failed(FailedPayload {
            error_kind: FailureKind::RuntimeError,
            error_message: "boom".to_string(),
            phase: FailurePhase::LlmResponse,
            partial_totals: InvocationTotals::default(),
            detail: None,
        })
    }

    fn archived() -> EventPayload {
        EventPayload::InvocationArchived(
            serde_json::from_value(json!({
                "worker_id": Uuid::now_v7(),
                "final_phase": "completed",
                "final_state_blob": [],
                "started_at_ms": 1,
                "terminal_at_ms": 2
            }))
            .expect("archived payload"),
        )
    }

    #[test]
    fn canonical_tool_loop_passes() {
        let mut t = Trace::new();
        t.push(triggered())
            .push(llm_request())
            .push(llm_dispatched())
            .push(llm_response())
            .push(tool_call())
            .push(tool_dispatched())
            .push(tool_result(false))
            .push(llm_request())
            .push(llm_dispatched())
            .push(llm_response())
            .push(completed())
            .push(archived());
        assert_valid_trace(&t.events);
    }

    #[test]
    fn synthetic_tool_error_and_sampling_pass() {
        let mut t = Trace::new();
        t.push(triggered())
            .push(llm_request())
            .push(llm_dispatched())
            .push(llm_response())
            // Synthetic error: a lone error result, no call/dispatched.
            .push(tool_result(true))
            .push(llm_request())
            .push(llm_dispatched())
            .push(llm_response())
            // Tool span with a nested sampling triple mid-execution.
            .push(tool_call())
            .push(llm_request())
            .push(llm_dispatched())
            .push(llm_response())
            .push(tool_dispatched())
            .push(tool_result(false))
            .push(llm_request())
            .push(llm_dispatched())
            .push(llm_response())
            .push(failed())
            .push(archived())
            .push(archived()); // sweeper republish
        assert_valid_trace(&t.events);
    }

    fn llm_failure() -> EventPayload {
        EventPayload::LlmFailure(crate::events::LlmFailurePayload {
            round: 0,
            call_id: Uuid::now_v7(),
            model: "claude-test".to_string(),
            error_kind: crate::events::LlmErrorKind::RateLimited,
            error_message: "rate limited".to_string(),
            duration_ms: 1,
            usage: None,
            origin: Default::default(),
            error_message_withheld: None,
        })
    }

    /// #447: a failure is a terminal for the triple, wherever the
    /// triple sits — an agent turn, or a sampling call nested inside a
    /// tool span, where the failure declines the server's request and
    /// the span carries on.
    #[test]
    fn llm_failure_closes_a_triple_at_either_level() {
        let mut t = Trace::new();
        t.push(triggered())
            .push(llm_request())
            .push(llm_dispatched())
            .push(llm_failure())
            .push(tool_call())
            .push(llm_request())
            .push(llm_dispatched())
            .push(llm_failure())
            .push(tool_dispatched())
            .push(tool_result(false))
            .push(failed())
            .push(archived());
        assert_valid_trace(&t.events);
    }

    /// The hole #447 was filed for, stated as a test: a request with no
    /// terminal at all. The oracle is where this invariant lives, so a
    /// runner that stopped publishing the failure has to fail *here*
    /// and not merely go unnoticed.
    #[test]
    fn llm_request_without_a_terminal_is_a_violation() {
        let mut t = Trace::new();
        t.push(triggered())
            .push(llm_request())
            .push(llm_dispatched())
            // no llm.response and no llm.failure — the invocation just
            // gives up, exactly as the runner used to.
            .push(failed())
            .push(archived());
        let violations = check_invocation_trace(&t.events).unwrap_err();
        assert!(
            violations
                .iter()
                .any(|v| v.message.contains("inside an LLM triple")),
            "{violations:?}"
        );
    }

    /// A failure is a terminal for the *call*, not a licence to skip
    /// `llm.dispatched`: the WAL records the middle state on the
    /// failure path too, so the trail must as well.
    #[test]
    fn llm_failure_without_dispatched_is_a_violation() {
        let mut t = Trace::new();
        t.push(triggered())
            .push(llm_request())
            .push(llm_failure())
            .push(failed())
            .push(archived());
        let violations = check_invocation_trace(&t.events).unwrap_err();
        assert!(
            violations
                .iter()
                .any(|v| v.message.contains("inside an LLM triple")),
            "{violations:?}"
        );
    }

    #[test]
    fn missing_dispatched_is_a_violation() {
        let mut t = Trace::new();
        t.push(triggered())
            .push(llm_request())
            .push(llm_response()) // skipped llm_dispatched
            .push(completed())
            .push(archived());
        let violations = check_invocation_trace(&t.events).unwrap_err();
        assert!(
            violations
                .iter()
                .any(|v| v.message.contains("inside an LLM triple")),
            "{violations:?}"
        );
    }

    #[test]
    fn two_terminals_are_a_violation() {
        let mut t = Trace::new();
        t.push(triggered())
            .push(completed())
            .push(failed())
            .push(archived());
        let violations = check_invocation_trace(&t.events).unwrap_err();
        assert!(
            violations
                .iter()
                .any(|v| v.message.contains("second terminal")),
            "{violations:?}"
        );
    }

    #[test]
    fn work_after_terminal_is_a_violation() {
        let mut t = Trace::new();
        t.push(triggered())
            .push(completed())
            .push(archived())
            .push(llm_request());
        let violations = check_invocation_trace(&t.events).unwrap_err();
        assert!(
            violations
                .iter()
                .any(|v| v.message.contains("after the terminal")),
            "{violations:?}"
        );
    }

    #[test]
    fn missing_archived_is_a_violation() {
        let mut t = Trace::new();
        t.push(triggered()).push(completed());
        let violations = check_invocation_trace(&t.events).unwrap_err();
        assert!(
            violations
                .iter()
                .any(|v| v.message.contains("never followed by invocation.archived")),
            "{violations:?}"
        );
    }

    #[test]
    fn missing_terminal_is_a_violation() {
        let mut t = Trace::new();
        t.push(triggered())
            .push(llm_request())
            .push(llm_dispatched());
        let violations = check_invocation_trace(&t.events).unwrap_err();
        assert!(
            violations
                .iter()
                .any(|v| v.message.contains("without a terminal")),
            "{violations:?}"
        );
    }

    #[test]
    fn foreign_invocation_id_is_a_violation() {
        let mut t = Trace::new();
        t.push(triggered()).push(completed()).push(archived());
        let mut foreign = Event::new(
            t.agent_id.clone(),
            Uuid::now_v7(), // different invocation
            archived(),
        );
        foreign.envelope.parent_event_id = t.cursor;
        t.events.push(foreign);
        let violations = check_invocation_trace(&t.events).unwrap_err();
        assert!(
            violations
                .iter()
                .any(|v| v.message.contains("differs from")),
            "{violations:?}"
        );
    }

    /// #155 constraint (c): the observational projection compares
    /// modulo host notices — the notice event and the sentinel-prefixed
    /// user messages it injected are both invisible to the comparison.
    #[test]
    fn observational_trace_is_modulo_host_notices() {
        // One archived payload for both traces: its `worker_id` is
        // minted per `archived()` call and is not part of the claim.
        let archive = archived();

        let mut reference = Trace::new();
        reference
            .push(triggered())
            .push(llm_request_with(vec![user_message("hi")]))
            .push(llm_dispatched())
            .push(llm_response())
            .push(completed())
            .push(archive.clone());

        let mut resumed = Trace::new();
        resumed
            .push(triggered())
            .push(host_notice())
            .push(llm_request_with(vec![
                user_message("hi"),
                user_message("<host-notice>resumed</host-notice>"),
            ]))
            .push(llm_dispatched())
            .push(llm_response())
            .push(completed())
            .push(archive);

        assert_eq!(
            observational_trace(&reference.events),
            observational_trace(&resumed.events),
            "host notices are invisible to the equivalence comparison"
        );
    }

    /// An archived payload from one fixed worker whose final state holds
    /// `messages`, serialised as the reducer serialises its conversation.
    fn archived_holding(messages: &[crate::events::Message]) -> EventPayload {
        EventPayload::InvocationArchived(crate::events::InvocationArchivedPayload {
            worker_id: crate::worker::WorkerId::new("oracle-worker").unwrap(),
            final_phase: "completed".to_string(),
            final_state_blob: serde_json::to_vec(&json!({
                "phase": "completed",
                "messages": messages,
            }))
            .unwrap(),
            started_at_ms: 1,
            terminal_at_ms: 2,
        })
    }

    /// The comparison reaches into the archived state, whatever encoding
    /// the event gives it on the wire (#981): a resumed run's final
    /// conversation holds the notice the resume injected, and that
    /// difference alone is invisible, while any other difference in the
    /// state is not.
    #[test]
    fn observational_trace_compares_the_archived_state_modulo_host_notices() {
        let ending_with = |messages: &[crate::events::Message]| {
            let mut t = Trace::new();
            t.push(triggered())
                .push(llm_request_with(vec![user_message("hi")]))
                .push(llm_dispatched())
                .push(llm_response())
                .push(completed())
                .push(archived_holding(messages));
            observational_trace(&t.events)
        };
        let reference = ending_with(&[user_message("hi")]);
        assert_eq!(
            reference,
            ending_with(&[
                user_message("hi"),
                user_message("<host-notice>resumed</host-notice>"),
            ]),
            "a notice inside the archived state is invisible to the comparison"
        );
        assert_ne!(
            reference,
            ending_with(&[user_message("hi"), user_message("not a notice")]),
            "anything else inside the archived state is load-bearing"
        );
    }

    /// The strip is sentinel-keyed, not user-role-keyed: an ordinary
    /// user message must never be silently dropped from the comparison.
    #[test]
    fn strip_leaves_ordinary_user_messages_alone() {
        let mut a = Trace::new();
        a.push(triggered())
            .push(llm_request_with(vec![user_message("hi")]))
            .push(llm_dispatched())
            .push(llm_response())
            .push(completed())
            .push(archived());

        let mut b = Trace::new();
        b.push(triggered())
            .push(llm_request_with(vec![
                user_message("hi"),
                user_message("not a notice"),
            ]))
            .push(llm_dispatched())
            .push(llm_response())
            .push(completed())
            .push(archived());

        assert_ne!(
            observational_trace(&a.events),
            observational_trace(&b.events),
            "a plain user message is load-bearing and must diverge"
        );
    }

    /// Host notices are published at step boundaries only: legal
    /// between actions, a violation inside a span.
    #[test]
    fn host_notice_legal_between_actions_only() {
        let mut ok = Trace::new();
        ok.push(triggered())
            .push(host_notice())
            .push(llm_request())
            .push(llm_dispatched())
            .push(llm_response())
            .push(completed())
            .push(archived());
        assert_valid_trace(&ok.events);

        let mut bad = Trace::new();
        bad.push(triggered())
            .push(llm_request())
            .push(host_notice()) // mid-triple
            .push(llm_dispatched())
            .push(llm_response())
            .push(completed())
            .push(archived());
        let violations = check_invocation_trace(&bad.events).unwrap_err();
        assert!(
            violations
                .iter()
                .any(|v| v.message.contains("inside an LLM triple")),
            "{violations:?}"
        );
    }

    #[test]
    fn broken_parent_chain_is_a_violation() {
        let mut t = Trace::new();
        t.push(triggered()).push(completed()).push(archived());
        t.events[2].envelope.parent_event_id = Some(Uuid::now_v7()); // dangling
        let violations = check_invocation_trace(&t.events).unwrap_err();
        assert!(
            violations
                .iter()
                .any(|v| v.message.contains("does not refer to an earlier event")),
            "{violations:?}"
        );
    }

    /// The resume of a run whose failed call left it in flight (issue
    /// 1108): the crashed incarnation's trace, and a trace for the resume
    /// that continues its chain from the crash, opening on `opening`.
    fn resumed_after_a_crash(opening: EventPayload) -> Trace {
        let mut crashed = Trace::new();
        crashed
            .push(triggered())
            .push(llm_request())
            .push(llm_dispatched());
        let mut resumed = Trace::new();
        resumed.invocation_id = crashed.invocation_id;
        resumed.cursor = crashed.cursor;
        resumed.push(opening);
        resumed
    }

    /// A resume that reproduces a failure whose ending was lost opens on
    /// the failed call's own `llm.failure`, republished with its original
    /// envelope: its parent is the crashed incarnation's `llm.dispatched`,
    /// outside the resume's trace, and the run's `failed` follows it.
    #[test]
    fn a_resume_may_open_on_the_reproduced_llm_failure() {
        let mut t = resumed_after_a_crash(llm_failure());
        t.push(failed()).push(archived());
        check_resume_trace(&t.events).expect("a reproduced failure, then the run's failed");
        let mut crashed_again = resumed_after_a_crash(llm_failure());
        crashed_again.push(failed());
        check_resume_trace_prefix(&crashed_again.events).expect("a prefix of one");
    }

    /// Only the run's `failed` may follow the reproduced `llm.failure`.
    #[test]
    fn only_the_runs_failed_follows_a_reproduced_llm_failure() {
        let mut t = resumed_after_a_crash(llm_failure());
        t.push(llm_request())
            .push(llm_dispatched())
            .push(llm_response())
            .push(completed())
            .push(archived());
        let violations = check_resume_trace(&t.events).unwrap_err();
        assert!(
            violations
                .iter()
                .any(|v| v.message.contains("after a reproduced llm.failure")),
            "{violations:?}"
        );
    }

    /// The opening is the resume's first event and nothing else: an
    /// `llm.failure` later, between actions, is still a violation, and so
    /// is any other first event whose parent is outside the trace.
    #[test]
    fn a_reproduced_llm_failure_opens_a_resume_and_nothing_else() {
        let mut late = Trace::new();
        late.push(host_notice())
            .push(llm_failure())
            .push(failed())
            .push(archived());
        let violations = check_resume_trace(&late.events).unwrap_err();
        assert!(
            violations
                .iter()
                .any(|v| v.message.contains("unexpected llm_failure between actions")),
            "{violations:?}"
        );

        let mut t = resumed_after_a_crash(failed());
        t.push(archived());
        let violations = check_resume_trace(&t.events).unwrap_err();
        assert!(
            violations
                .iter()
                .any(|v| v.message.contains("does not refer to an earlier event")),
            "{violations:?}"
        );

        let mut fresh = Trace::new();
        fresh.push(llm_failure()).push(failed()).push(archived());
        let violations = check_invocation_trace(&fresh.events).unwrap_err();
        assert!(
            violations
                .iter()
                .any(|v| v.message.contains("must start with triggered")),
            "{violations:?}"
        );
    }

    /// A resume whose last call's `llm.response` may have been lost opens
    /// on that event, republished with its original envelope: its parent is
    /// the crashed incarnation's `llm.dispatched`, outside the resume's
    /// trace, and the run goes on from between actions (issue 1168).
    #[test]
    fn a_resume_may_open_on_a_republished_llm_response() {
        let mut t = resumed_after_a_crash(llm_response());
        t.push(tool_call())
            .push(tool_dispatched())
            .push(tool_result(false))
            .push(llm_request())
            .push(llm_dispatched())
            .push(llm_response())
            .push(completed())
            .push(archived());
        check_resume_trace(&t.events).expect("a republished response, then the run goes on");
        let mut crashed_again = resumed_after_a_crash(llm_response());
        crashed_again.push(tool_call());
        check_resume_trace_prefix(&crashed_again.events).expect("a prefix of one");
    }

    /// Only the opening may be a republished `llm.response`: one later,
    /// between actions, is still a violation, and so is one opening a
    /// fresh run.
    #[test]
    fn a_republished_llm_response_opens_a_resume_and_nothing_else() {
        let mut late = Trace::new();
        late.push(host_notice())
            .push(llm_response())
            .push(completed())
            .push(archived());
        let violations = check_resume_trace(&late.events).unwrap_err();
        assert!(
            violations.iter().any(|v| v
                .message
                .contains("unexpected llm_response between actions")),
            "{violations:?}"
        );

        let mut fresh = Trace::new();
        fresh
            .push(llm_response())
            .push(completed())
            .push(archived());
        let violations = check_invocation_trace(&fresh.events).unwrap_err();
        assert!(
            violations
                .iter()
                .any(|v| v.message.contains("must start with triggered")),
            "{violations:?}"
        );
    }

    /// A resume whose last call was a failed sampling or elicitation call,
    /// whose `llm.failure` may have been lost, opens on that event,
    /// republished with its original envelope, and the run goes on from
    /// between actions: that failure ends no run (issue 1167). An agent
    /// turn's still ends it ([`only_the_runs_failed_follows_a_reproduced_llm_failure`]).
    #[test]
    fn a_resume_may_open_on_a_server_requests_republished_llm_failure() {
        for origin in [
            LlmCallOrigin::Sampling {
                server: "srv".to_string(),
            },
            LlmCallOrigin::Elicitation {
                server: "srv".to_string(),
            },
        ] {
            let EventPayload::LlmFailure(mut failure) = llm_failure() else {
                unreachable!()
            };
            failure.origin = origin;
            let mut t = resumed_after_a_crash(EventPayload::LlmFailure(failure.clone()));
            t.push(host_notice())
                .push(llm_request())
                .push(llm_dispatched())
                .push(llm_response())
                .push(completed())
                .push(archived());
            check_resume_trace(&t.events).expect("a republished failure, then the run goes on");
            let mut ended = resumed_after_a_crash(EventPayload::LlmFailure(failure));
            ended.push(failed()).push(archived());
            assert!(
                check_resume_trace(&ended.events).is_ok(),
                "the run may still end after it, on its own failed"
            );
        }
    }
}
