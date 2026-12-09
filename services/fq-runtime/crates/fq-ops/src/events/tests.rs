//! Unit tests for [`super`]. Extracted from the parent module so the
//! file that ships is the file you read (#390); `super::*` keeps the
//! same access it had inline.

use super::*;
use serde_json::json;

#[test]
fn round_trip_triggered_event() {
    let invocation_id = Uuid::now_v7();
    let event = Event::new(
        AgentId::new("researcher").unwrap(),
        invocation_id,
        EventPayload::Triggered(TriggeredPayload {
            trigger_id: None,
            trigger_source: TriggerSource::Manual,
            trigger_subject: None,
            trigger_payload: json!({"topic": "rust async"}),
            config_snapshot: ConfigSnapshot {
                name: "researcher".to_string(),
                model: "claude-haiku".to_string(),
                system_prompt: "You are a research agent.".to_string(),
                tools: vec!["read".to_string(), "web_search".to_string()],
                sandbox: SandboxSnapshot {
                    fs_read: vec!["/docs".to_string()],
                    fs_write: vec![],
                    network: vec![],
                    env: vec![],
                    exec_cwd: vec![],
                },
                budget: Some(0.50),
                ..Default::default()
            },
        }),
    );

    assert_eq!(event.subject(), "fq.agent.researcher.triggered");
    assert_eq!(event.envelope.schema_version, SCHEMA_VERSION);
    assert_eq!(event.envelope.agent_id, "researcher");
    assert_eq!(event.envelope.trace_id, event.envelope.invocation_id);
    assert!(event.envelope.parent_event_id.is_none());
    assert_eq!(event.envelope.schema_id, "factor-q/triggered@1");

    let json = serde_json::to_string(&event).unwrap();
    let round_tripped: Event = serde_json::from_str(&json).unwrap();
    assert_eq!(round_tripped.envelope.agent_id, event.envelope.agent_id);
    assert_eq!(
        round_tripped.envelope.invocation_id,
        event.envelope.invocation_id
    );
    match round_tripped.payload {
        EventPayload::Triggered(p) => {
            assert!(matches!(p.trigger_source, TriggerSource::Manual));
            assert_eq!(p.config_snapshot.name, "researcher");
        }
        _ => panic!("wrong payload type"),
    }
}

/// A `triggered` event written before triggers had an identity — no
/// `trigger_id` key at all — still deserialises, and reads as "no
/// identity recorded" rather than failing.
///
/// This is the replay / older-peer case, and the reason the field is
/// optional: the log is append-only and full of events that predate it,
/// so a required field would break every reader of the existing log at
/// once (the required `EventView::seq` that broke the dashboard is the
/// same mistake, already paid for once).
#[test]
fn a_triggered_event_written_before_the_identity_still_deserialises() {
    let json = json!({
        "envelope": {
            "schema_version": SCHEMA_VERSION,
            "event_id": "01890000-0000-7000-8000-000000000001",
            "parent_event_id": null,
            "trace_id": "01890000-0000-7000-8000-000000000002",
            "agent_id": "researcher",
            "invocation_id": "01890000-0000-7000-8000-000000000002",
            "schema_id": "factor-q/triggered@1",
            "timestamp": "2026-01-02T03:04:05Z",
            "cost": null
        },
        "payload": {
            "event_type": "triggered",
            "payload": {
                "trigger_source": "subject",
                "trigger_subject": "fq.trigger.researcher",
                "trigger_payload": {"topic": "rust async"},
                "config_snapshot": {
                    "name": "researcher",
                    "model": "claude-haiku",
                    "system_prompt": "You are a research agent.",
                    "tools": [],
                    "sandbox": {
                        "fs_read": [], "fs_write": [], "network": [], "env": [], "exec_cwd": []
                    },
                    "budget": null
                }
            }
        }
    })
    .to_string();

    let event: Event = serde_json::from_str(&json).expect("an event without trigger_id parses");
    match event.payload {
        EventPayload::Triggered(p) => {
            assert!(
                p.trigger_id.is_none(),
                "an event that never carried an identity has none to report"
            );
            assert_eq!(p.trigger_subject.as_deref(), Some("fq.trigger.researcher"));
        }
        other => panic!("expected Triggered, got {other:?}"),
    }
}

#[test]
fn subjects_for_all_event_types() {
    let agent = "test-agent";
    assert_eq!(
        subjects::agent_triggered(agent),
        "fq.agent.test-agent.triggered"
    );
    assert_eq!(
        subjects::agent_llm_request(agent),
        "fq.agent.test-agent.llm.request"
    );
    assert_eq!(
        subjects::agent_llm_response(agent),
        "fq.agent.test-agent.llm.response"
    );
    assert_eq!(
        subjects::agent_tool_call(agent),
        "fq.agent.test-agent.tool.call"
    );
    assert_eq!(
        subjects::agent_tool_result(agent),
        "fq.agent.test-agent.tool.result"
    );
    assert_eq!(
        subjects::agent_completed(agent),
        "fq.agent.test-agent.completed"
    );
    assert_eq!(subjects::agent_failed(agent), "fq.agent.test-agent.failed");
    assert_eq!(
        subjects::agent_invocation_ambiguous(agent),
        "fq.agent.test-agent.invocation.ambiguous"
    );
    assert_eq!(
        subjects::agent_invocation_stuck(agent),
        "fq.agent.test-agent.invocation.stuck"
    );
    assert_eq!(
        subjects::agent_invocation_deferred(agent),
        "fq.agent.test-agent.invocation.deferred"
    );
    assert_eq!(subjects::worker_orphaned("w1"), "fq.worker.w1.orphaned");
}

/// `invocation.deferred` (#278) lands inside `fq.agent.*.invocation.*`
/// like `invocation.stuck`, names the invocation on the envelope, and
/// serialises its reason as the string the schema doc promises.
#[test]
fn invocation_deferred_is_agent_scoped_and_names_its_reason() {
    let invocation_id = Uuid::now_v7();
    let event = Event::new(
        AgentId::new("researcher").unwrap(),
        invocation_id,
        EventPayload::InvocationDeferred(crate::events::InvocationDeferredPayload {
            reason: crate::events::DeferralReason::RateLimited,
            model: "moonshotai/kimi-k3".to_string(),
            retry_after_ms: 300_000,
        }),
    );
    assert_eq!(event.subject(), "fq.agent.researcher.invocation.deferred");
    assert_eq!(event.envelope.schema_id, "factor-q/invocation_deferred@1");
    assert_eq!(event.envelope.invocation_id, invocation_id);
    assert_eq!(event.payload.event_type(), "invocation_deferred");
    assert!(!event.payload.is_transient(), "a deferral is history");
    // Internally tagged: the wire shape is `{event_type, payload}`.
    let json = serde_json::to_value(&event.payload).unwrap();
    assert_eq!(json["event_type"], "invocation_deferred");
    assert_eq!(json["payload"]["reason"], "rate_limited");
    assert_eq!(json["payload"]["model"], "moonshotai/kimi-k3");
    assert_eq!(json["payload"]["retry_after_ms"], 300_000);
}

fn held_ending(
    totals: Option<crate::events::RecordedTotals>,
) -> crate::events::InvocationEndingHeldPayload {
    crate::events::InvocationEndingHeldPayload {
        outcome: crate::events::HeldOutcome::Failed,
        ended_at_ms: 2_000,
        started_at_ms: 1_000,
        worker_id: crate::worker::WorkerId::new("daemon-1").unwrap(),
        reason: crate::events::EndingHeldReason::PayloadTooLarge,
        totals,
    }
}

/// `invocation.ending_held` lands inside `fq.agent.*.invocation.*`,
/// where the coordination consumer reads, names the run on the envelope,
/// and is history rather than transient signal. A new kind is additive:
/// its envelope declares the version every other event does, and the
/// version stays 3 (`schema_version_constant_is_three`), so a reader of
/// this version reads it and a build without the kind lands it on
/// `Unknown` rather than halting.
#[test]
fn a_held_ending_is_agent_scoped_and_keeps_the_envelope_version() {
    let invocation_id = Uuid::now_v7();
    let event = Event::new(
        AgentId::new("researcher").unwrap(),
        invocation_id,
        EventPayload::InvocationEndingHeld(held_ending(Some(crate::events::RecordedTotals {
            total_llm_calls: 3,
            total_tool_calls: 2,
            total_cost: 0.25,
        }))),
    );
    assert_eq!(
        event.subject(),
        "fq.agent.researcher.invocation.ending_held"
    );
    assert_eq!(
        event.envelope.schema_id,
        "factor-q/invocation_ending_held@1"
    );
    assert_eq!(event.payload.event_type(), "invocation_ending_held");
    assert_eq!(event.envelope.invocation_id, invocation_id);
    assert!(!event.payload.is_transient(), "a run's ending is history");
    assert_eq!(event.envelope.schema_version, 3);
    assert_eq!(event.envelope.schema_version, SCHEMA_VERSION);

    let json = serde_json::to_value(&event.payload).unwrap();
    assert_eq!(json["event_type"], "invocation_ending_held");
    assert_eq!(json["payload"]["outcome"], "failed");
    assert_eq!(json["payload"]["reason"], "payload_too_large");
    assert_eq!(json["payload"]["worker_id"], "daemon-1");
    assert_eq!(json["payload"]["totals"]["total_llm_calls"], 3);
    assert!(
        json["payload"]["totals"].get("total_duration_ms").is_none(),
        "the totals carry no duration: the rows do not hold the one a run's ending carries"
    );

    // Without totals the field is absent, and absent reads back as none.
    let bare = serde_json::to_value(held_ending(None)).unwrap();
    assert!(bare.get("totals").is_none(), "{bare}");
    let back: crate::events::InvocationEndingHeldPayload = serde_json::from_value(bare).unwrap();
    assert_eq!(back, held_ending(None));
}

/// A reason a newer build adds reads as `Unknown` here, so one new
/// reason never makes the whole event unreadable.
#[test]
fn a_held_ending_reads_a_reason_it_does_not_know() {
    let mut json = serde_json::to_value(held_ending(None)).unwrap();
    json["reason"] = json!("a_reason_from_a_newer_build");
    let back: crate::events::InvocationEndingHeldPayload = serde_json::from_value(json).unwrap();
    assert_eq!(back.reason, crate::events::EndingHeldReason::Unknown);
}

/// An operator signal is daemon-scoped: one `fq.system.*` subject
/// whatever its source, the runtime on the envelope, and what it
/// concerns in the payload. The three co-located derivations —
/// `subject()`, `schema_id()`, `event_type()` — are asserted together
/// because a payload that answered two of them consistently and the
/// third from a stale copy is exactly the drift the co-location exists
/// to prevent (#453's shape).
#[test]
fn an_operator_signal_is_system_scoped_and_names_its_kind() {
    let runtime_id = Uuid::now_v7();
    let invocation_id = Uuid::now_v7();
    let event = Event::system(
        runtime_id,
        EventPayload::OperatorSignal(
            crate::events::OperatorSignalPayload::notification(
                crate::events::SignalKind::registered(
                    crate::events::operator_signal::kinds::PRICING_CHANGE_REFUSED,
                ),
                "moonshotai/kimi-k3 input price moved 6.2x; kept the prior price",
            )
            .with_detail(json!({"model": "moonshotai/kimi-k3", "ratio": 6.2}))
            .about_invocation(AgentId::new("researcher").unwrap(), invocation_id),
        ),
    );

    assert_eq!(event.subject(), "fq.system.operator_signal");
    assert_eq!(event.envelope.schema_id, "factor-q/operator_signal@1");
    assert_eq!(event.payload.event_type(), "operator_signal");
    assert!(
        !event.payload.is_transient(),
        "a signal an operator has not seen yet is history, not a ping"
    );
    // Daemon-scoped: the envelope names the runtime, and the invocation
    // the signal concerns is payload data (see `SignalReferences`).
    assert_eq!(event.envelope.agent_id, AgentId::system());
    assert_eq!(event.envelope.invocation_id, runtime_id);

    // Internally tagged: the wire shape is `{event_type, payload}`.
    let json = serde_json::to_value(&event.payload).unwrap();
    assert_eq!(json["event_type"], "operator_signal");
    assert_eq!(json["payload"]["severity"], "notification");
    assert_eq!(json["payload"]["kind"], "pricing.change_refused");
    assert_eq!(json["payload"]["references"]["agent_id"], "researcher");
    assert_eq!(
        json["payload"]["references"]["invocation_id"],
        invocation_id.to_string()
    );
}

/// `invocation.stuck` must land inside `fq.agent.*.invocation.*` — the
/// coordination consumer's filter — and name the invocation on the
/// envelope rather than in the payload, so it reads like every other
/// per-invocation fact.
#[test]
fn invocation_stuck_is_agent_scoped_and_names_the_invocation_on_the_envelope() {
    let invocation_id = Uuid::now_v7();
    let event = Event::new(
        AgentId::new("researcher").unwrap(),
        invocation_id,
        EventPayload::InvocationStuck(crate::events::InvocationStuckPayload {
            last_step_at_ms: 1_700_000_000_000,
            stuck_after_ms: 4_210_000,
            phase: "awaiting_model".to_string(),
            step_index: 7,
        }),
    );
    assert_eq!(event.subject(), "fq.agent.researcher.invocation.stuck");
    assert_eq!(event.envelope.schema_id, "factor-q/invocation_stuck@1");
    assert_eq!(event.envelope.invocation_id, invocation_id);
    assert_eq!(event.payload.event_type(), "invocation_stuck");
    // It is history, not a ping: the operator surface serves it.
    assert!(!event.payload.is_transient());
}

#[test]
fn invocation_archived_subject_is_agent_scoped() {
    // `InvocationArchived` rides on the same agent-scoped
    // namespace as `InvocationAmbiguous` so the coordination
    // consumer's `fq.agent.*.invocation.*` filter catches it.
    let agent_id = AgentId::new("researcher").unwrap();
    let invocation_id = Uuid::now_v7();
    let worker_id = crate::worker::WorkerId::new("worker-007").unwrap();
    let event = Event::new(
        agent_id,
        invocation_id,
        EventPayload::InvocationArchived(InvocationArchivedPayload {
            worker_id: worker_id.clone(),
            final_phase: "completed".to_string(),
            final_state_blob: vec![1, 2, 3],
            started_at_ms: 1_700_000_000_000,
            terminal_at_ms: 1_700_000_001_000,
        }),
    );
    assert_eq!(event.subject(), "fq.agent.researcher.invocation.archived");
    assert_eq!(event.envelope.schema_id, "factor-q/invocation_archived@1");
    assert_eq!(event.envelope.invocation_id, invocation_id);
    match &event.payload {
        EventPayload::InvocationArchived(p) => {
            assert_eq!(p.worker_id, worker_id);
            assert_eq!(p.final_phase, "completed");
            assert_eq!(p.final_state_blob, vec![1, 2, 3]);
        }
        other => panic!("wrong payload variant: {other:?}"),
    }
}

#[test]
fn invocation_archive_acked_subject_is_worker_scoped() {
    // The ack rides on `fq.worker.{worker_id}.invocation.archive_acked`
    // so a worker can subscribe to its own acks with a
    // single filter. Coordination consumer's
    // `fq.agent.*.invocation.*` filter does not match.
    let agent_id = AgentId::new("researcher").unwrap();
    let invocation_id = Uuid::now_v7();
    let worker_id = crate::worker::WorkerId::new("worker-007").unwrap();
    let event = Event::new(
        agent_id,
        invocation_id,
        EventPayload::InvocationArchiveAcked(InvocationArchiveAckedPayload {
            worker_id: worker_id.clone(),
        }),
    );
    assert_eq!(
        event.subject(),
        "fq.worker.worker-007.invocation.archive_acked"
    );
    assert_eq!(
        event.envelope.schema_id,
        "factor-q/invocation_archive_acked@1"
    );
    // Envelope keeps the real invocation_id so the worker
    // can identify which row to delete.
    assert_eq!(event.envelope.invocation_id, invocation_id);
}

#[test]
fn invocation_operator_recovered_subject_is_agent_scoped() {
    // Operator-issued; rides on the same agent-scoped
    // namespace as `InvocationArchived` so the coordination
    // consumer's `fq.agent.*.invocation.*` filter catches it.
    let agent_id = AgentId::new("researcher").unwrap();
    let invocation_id = Uuid::now_v7();
    let event = Event::new(
        agent_id,
        invocation_id,
        EventPayload::InvocationOperatorRecovered(InvocationOperatorRecoveredPayload {
            action: "drop".to_string(),
            final_phase: "failed".to_string(),
            reason: Some("stuck on flaky network call".to_string()),
            requested_by: None,
            archive: None,
            totals: None,
        }),
    );
    assert_eq!(
        event.subject(),
        "fq.agent.researcher.invocation.operator_recovered"
    );
    assert_eq!(
        event.envelope.schema_id,
        "factor-q/invocation_operator_recovered@1"
    );
    assert_eq!(event.envelope.invocation_id, invocation_id);
    match &event.payload {
        EventPayload::InvocationOperatorRecovered(p) => {
            assert_eq!(p.action, "drop");
            assert_eq!(p.final_phase, "failed");
            assert_eq!(p.reason.as_deref(), Some("stuck on flaky network call"));
        }
        other => panic!("wrong payload variant: {other:?}"),
    }
}

#[test]
fn invocation_operator_recovered_payload_omits_reason_when_none() {
    // `reason` is operator-supplied; absence should
    // serialise as missing rather than `null`.
    let event = Event::new(
        AgentId::new("r").unwrap(),
        Uuid::now_v7(),
        EventPayload::InvocationOperatorRecovered(InvocationOperatorRecoveredPayload {
            action: "drop".to_string(),
            final_phase: "failed".to_string(),
            reason: None,
            requested_by: None,
            archive: None,
            totals: None,
        }),
    );
    let body = serde_json::to_value(&event.payload).unwrap();
    assert!(
        body.get("reason").is_none(),
        "reason should be omitted when None, got {body}"
    );
}

/// A drop's `requested_by` and `archive` (issue 1070): written when
/// known and omitted when not; read back as written; an `archive` value a
/// later build adds reads as `unknown`, with the rest of the drop; and a
/// drop from before the fields reads with neither.
#[test]
fn a_drops_requester_and_archive_are_written_read_and_degrade() {
    let payload = InvocationOperatorRecoveredPayload {
        action: "drop".to_string(),
        final_phase: "failed".to_string(),
        reason: None,
        requested_by: Some("on-call".to_string()),
        archive: Some(DropArchive::WillNotCome),
        totals: None,
    };
    let body = serde_json::to_value(&payload).unwrap();
    assert_eq!(body["requested_by"], "on-call");
    assert_eq!(body["archive"], "none");
    let back: InvocationOperatorRecoveredPayload = serde_json::from_value(body).unwrap();
    assert_eq!(back.requested_by.as_deref(), Some("on-call"));
    assert_eq!(back.archive, Some(DropArchive::WillNotCome));
    assert_eq!(
        serde_json::to_value(DropArchive::Pending).unwrap(),
        "pending"
    );

    let unrecorded = serde_json::to_value(InvocationOperatorRecoveredPayload {
        requested_by: None,
        archive: None,
        ..payload
    })
    .unwrap();
    assert!(
        unrecorded.get("requested_by").is_none() && unrecorded.get("archive").is_none(),
        "not recorded is omitted, not null: {unrecorded}"
    );

    let later: InvocationOperatorRecoveredPayload = serde_json::from_value(serde_json::json!({
        "action": "drop",
        "final_phase": "failed",
        "requested_by": "on-call",
        "archive": "a value a later build adds",
    }))
    .unwrap();
    assert_eq!(later.archive, Some(DropArchive::Unknown));
    assert_eq!(later.requested_by.as_deref(), Some("on-call"));

    let earlier: InvocationOperatorRecoveredPayload =
        serde_json::from_value(serde_json::json!({"action": "drop", "final_phase": "failed"}))
            .unwrap();
    assert_eq!((earlier.requested_by, earlier.archive), (None, None));
}

#[test]
fn worker_heartbeat_subject_reads_from_payload_not_envelope() {
    // The subject for a WorkerHeartbeat is built from the
    // payload's `worker_id`, not from `envelope.agent_id`
    // (which is the system sentinel for runtime-tier events).
    // This is the design call made on 2026-05-16 — worker is
    // its own scope, parallel to agent.
    let runtime_id = Uuid::now_v7();
    let worker_id = crate::worker::WorkerId::new("worker-007").unwrap();
    let event = Event::system(
        runtime_id,
        EventPayload::WorkerHeartbeat(WorkerHeartbeatPayload {
            worker_id: worker_id.clone(),
            last_step_at_ms: None,
        }),
    );
    assert_eq!(event.subject(), "fq.worker.worker-007.heartbeat");
    assert_eq!(event.envelope.schema_id, "factor-q/worker_heartbeat@1");
    // The envelope's agent_id remains the system sentinel —
    // worker events aren't tied to an agent. The payload is
    // where the worker_id lives.
    assert_eq!(event.envelope.agent_id.as_str(), "system");
    match &event.payload {
        EventPayload::WorkerHeartbeat(p) => assert_eq!(p.worker_id, worker_id),
        other => panic!("wrong payload variant: {other:?}"),
    }
}

#[test]
fn validate_token_accepts_typical_ids() {
    for ok in [
        "agent",
        "agent_1",
        "agent-1",
        "a",
        "system",
        "worker-001",
        "01HXJABC0123456789", // ulid-shaped
    ] {
        assert!(
            subjects::validate_token(ok).is_ok(),
            "expected {ok:?} to be a valid subject token"
        );
    }
}

#[test]
fn validate_token_rejects_dot_wildcard_whitespace_and_empty() {
    use subjects::SubjectTokenError;
    assert_eq!(
        subjects::validate_token(""),
        Err(SubjectTokenError::Empty),
        "empty token should be rejected"
    );
    for bad in ["foo.bar", "agent*", "agent>", "has space", "has\ttab"] {
        assert!(
            matches!(
                subjects::validate_token(bad),
                Err(SubjectTokenError::InvalidChar(_))
            ),
            "expected {bad:?} to be rejected as invalid"
        );
    }
}

#[test]
fn tool_result_error_kind_serialises() {
    let payload = ToolResultPayload {
        round: 0,
        tool_name: String::new(),
        tool_call_id: crate::events::ToolCallId::new("toolu_01ABC").unwrap(),
        output: "Path /etc/passwd is outside allowed scope".to_string(),
        is_error: true,
        error_kind: Some(ToolErrorKind::SandboxViolation),
        duration_ms: 1,
    };
    let json = serde_json::to_value(&payload).unwrap();
    assert_eq!(json["error_kind"], "sandbox_violation");
    assert_eq!(json["is_error"], true);
}

#[test]
fn tool_result_success_omits_error_kind() {
    let payload = ToolResultPayload {
        round: 0,
        tool_name: String::new(),
        tool_call_id: crate::events::ToolCallId::new("toolu_01ABC").unwrap(),
        output: "file contents".to_string(),
        is_error: false,
        error_kind: None,
        duration_ms: 12,
    };
    let json = serde_json::to_value(&payload).unwrap();
    assert_eq!(json.get("error_kind"), None);
    assert_eq!(json["is_error"], false);
}

#[test]
fn envelope_default_fields_on_new_event() {
    let invocation_id = Uuid::now_v7();
    let event = Event::new(
        AgentId::new("test-agent").unwrap(),
        invocation_id,
        EventPayload::LlmDispatched(LlmDispatchedPayload {
            call_id: Uuid::now_v7(),
            model: "claude-haiku".to_string(),
        }),
    );
    assert!(event.envelope.parent_event_id.is_none());
    assert_eq!(event.envelope.trace_id, invocation_id);
    assert_eq!(event.envelope.invocation_id, invocation_id);
    assert_eq!(event.envelope.agent_id, "test-agent");
    assert_eq!(event.envelope.schema_id, "factor-q/llm_dispatched@1");
    assert!(event.annotations.is_empty());
}

#[test]
fn event_for_system_uses_runtime_id_as_trace_id() {
    let runtime_id = Uuid::now_v7();
    let event = Event::system(
        runtime_id,
        EventPayload::SystemStartup(SystemStartupPayload {
            runtime_id,
            version: "0.1.0".to_string(),
            nats_url: "nats://localhost:4222".to_string(),
            agents_loaded: 0,
            pricing_entries: 0,
            pricing_table: None,
        }),
    );
    assert_eq!(event.envelope.trace_id, runtime_id);
    assert_eq!(event.envelope.invocation_id, runtime_id);
    assert_eq!(event.envelope.agent_id, "system");
    assert!(event.envelope.parent_event_id.is_none());
}

#[test]
fn annotations_skip_serialise_when_empty() {
    let invocation_id = Uuid::now_v7();
    let event = Event::new(
        AgentId::new("test-agent").unwrap(),
        invocation_id,
        EventPayload::Triggered(TriggeredPayload {
            trigger_id: None,
            trigger_source: TriggerSource::Manual,
            trigger_subject: None,
            trigger_payload: json!({}),
            config_snapshot: ConfigSnapshot {
                name: "t".to_string(),
                model: "m".to_string(),
                system_prompt: String::new(),
                tools: vec![],
                sandbox: SandboxSnapshot::default(),
                budget: None,
                ..Default::default()
            },
        }),
    );
    let json = serde_json::to_value(&event).unwrap();
    assert!(json.get("annotations").is_none());
    assert!(json.get("envelope").is_some());
}

/// The version is pinned by a test so a bump is always a deliberate,
/// reviewable line in a diff rather than a side effect. v3 came with
/// ADR-0034: `Message` became an enum over turn kinds and `llm.response`
/// an ordered part list.
#[test]
fn schema_version_constant_is_three() {
    assert_eq!(SCHEMA_VERSION, 3);
}

/// The consumer barrier must strip reasoning from the **payload**, not
/// just the annotations.
///
/// Reasoning became a payload part in ADR-0034, which moved it from the
/// side of the barrier that was stripped to the side that was not. This
/// pins the rule while it is still cheap: `for_consumer_context` has no
/// production caller until multi-node lands (#414), so writing it now
/// costs nothing and writing it later means retrofitting a discipline
/// onto a shipped graph.
///
/// Fresh-context verification is the reason: a verifier that can see the
/// producer's working is no longer independent of the path that produced
/// it.
#[test]
fn the_consumer_barrier_strips_reasoning_from_a_response_payload() {
    let event = Event::new(
        AgentId::new("producer").unwrap(),
        Uuid::now_v7(),
        EventPayload::LlmResponse(LlmResponsePayload {
            round: 1,
            origin: LlmCallOrigin::AgentTurn,
            call_id: Uuid::now_v7(),
            parts: vec![
                AssistantPart::Reasoning(Reasoning {
                    model: "kimi-k2".to_string(),
                    content: ReasoningContent::Plain {
                        text: "the working a verifier must not see".to_string(),
                    },
                }),
                AssistantPart::Text {
                    text: "the answer a verifier may see".to_string(),
                },
            ],
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
            parts_withheld: None,
        }),
    );

    let view = event.for_consumer_context();
    let EventPayload::LlmResponse(seen) = &view.payload else {
        panic!("variant must be preserved");
    };
    assert!(
        !seen
            .parts
            .iter()
            .any(|p| matches!(p, AssistantPart::Reasoning(_))),
        "a consuming agent must never see upstream reasoning"
    );
    assert_eq!(
        seen.text().as_deref(),
        Some("the answer a verifier may see"),
        "the barrier removes the working, not the output — a consumer is \
         entitled to the producer's typed result"
    );

    // The stored event is untouched: the barrier is a view, and the log
    // keeps everything for humans, debugging and the learning loop.
    let EventPayload::LlmResponse(stored) = &event.payload else {
        unreachable!()
    };
    assert!(
        stored
            .parts
            .iter()
            .any(|p| matches!(p, AssistantPart::Reasoning(_))),
        "stripping is for the consumer path only; the log retains it"
    );
}

/// The same rule on the request side, where prior assistant turns are
/// replayed — the larger leak, since a request carries the whole
/// conversation rather than one turn.
#[test]
fn the_consumer_barrier_strips_reasoning_from_replayed_messages() {
    let event = Event::new(
        AgentId::new("producer").unwrap(),
        Uuid::now_v7(),
        EventPayload::LlmRequest(LlmRequestPayload {
            call_id: Uuid::now_v7(),
            model: "kimi-k2".to_string(),
            messages: vec![
                Message::user("go"),
                Message::Assistant {
                    parts: vec![
                        AssistantPart::Reasoning(Reasoning {
                            model: "kimi-k2".to_string(),
                            content: ReasoningContent::Plain {
                                text: "private working".to_string(),
                            },
                        }),
                        AssistantPart::Text {
                            text: "public answer".to_string(),
                        },
                    ],
                },
            ],
            tools_available: vec![],
            request_params: RequestParams {
                effort: None,
                temperature: None,
                max_tokens: None,
            },
            origin: LlmCallOrigin::AgentTurn,
        }),
    );

    let view = event.for_consumer_context();
    let EventPayload::LlmRequest(seen) = &view.payload else {
        panic!("variant must be preserved");
    };
    let leaked = seen.messages.iter().any(|m| match m {
        Message::Assistant { parts } => parts
            .iter()
            .any(|p| matches!(p, AssistantPart::Reasoning(_))),
        _ => false,
    });
    assert!(!leaked, "replayed reasoning must not cross the barrier");
    assert_eq!(
        seen.messages[1].text().as_deref(),
        Some("public answer"),
        "the assistant turn survives without its working"
    );
}

/// **I7 at the boundary: absence and opacity are different facts.**
///
/// This is the reduction that keeps parts internal, and the place the
/// distinction is most easily lost — an opaque block has no text, so the
/// lazy reduction reports "no reasoning" and an operator reading the
/// transcript concludes the model did not think. It did; we just cannot
/// read what it thought.
///
/// All four honest states, pinned.
#[test]
fn reducing_reasoning_keeps_absence_and_opacity_distinct() {
    fn reasoning(content: ReasoningContent) -> Vec<AssistantPart> {
        vec![AssistantPart::Reasoning(Reasoning {
            model: "m".to_string(),
            content,
        })]
    }

    // 1. No reasoning at all.
    assert!(
        reduce_reasoning(&[AssistantPart::Text {
            text: "hi".to_string()
        }])
        .is_none(),
        "a turn with no reasoning reduces to None"
    );

    // 2. Readable, nothing withheld.
    let plain = reduce_reasoning(&reasoning(ReasoningContent::Plain {
        text: "worked it out".to_string(),
    }))
    .expect("plain reasoning is present");
    assert_eq!(plain.text.as_deref(), Some("worked it out"));
    assert!(!plain.has_opaque());

    // 3. Readable plus a token we carry but cannot read.
    let signed = reduce_reasoning(&reasoning(ReasoningContent::Signed {
        text: "worked it out".to_string(),
        token: serde_json::json!("sig"),
    }))
    .expect("signed reasoning is present");
    assert_eq!(signed.text.as_deref(), Some("worked it out"));
    assert!(
        signed.has_opaque(),
        "the signature must be carried, not dropped"
    );

    // 4. The one that matters: no text, and still present.
    let opaque = reduce_reasoning(&reasoning(ReasoningContent::Opaque {
        token: serde_json::json!("blob"),
    }))
    .expect("opaque reasoning is PRESENT, not absent — this is I7");
    assert!(opaque.text.is_none(), "there is genuinely nothing to read");
    assert!(
        opaque.has_opaque(),
        "…but the turn still carried reasoning, and the surface must say so"
    );
}

/// The provider vocabulary must not cross the boundary: what reaches the
/// operator is text and opacity, never the three-way shape or the model
/// tie (ADR-0034 D3).
#[test]
fn the_reduction_drops_provider_vocabulary() {
    let reduced = reduce_reasoning(&[AssistantPart::Reasoning(Reasoning {
        model: "kimi-k2".to_string(),
        content: ReasoningContent::Signed {
            text: "t".to_string(),
            token: serde_json::json!("sig"),
        },
    })])
    .expect("present");
    let json = serde_json::to_string(&reduced).unwrap();
    assert!(
        !json.contains("kimi-k2"),
        "the model tie is an internal concern; it must not reach the operator surface: {json}"
    );
    assert!(
        !json.contains("signed"),
        "nor should the three-way shape: {json}"
    );
}

/// Several reasoning parts in one turn join, for the same reason text
/// parts do — the operator asked what the turn thought, not how the
/// provider chunked it.
#[test]
fn multiple_reasoning_parts_join() {
    let parts = vec![
        AssistantPart::Reasoning(Reasoning {
            model: "m".to_string(),
            content: ReasoningContent::Plain {
                text: "first".to_string(),
            },
        }),
        AssistantPart::Reasoning(Reasoning {
            model: "m".to_string(),
            content: ReasoningContent::Plain {
                text: "second".to_string(),
            },
        }),
    ];
    let reduced = reduce_reasoning(&parts).expect("present");
    assert_eq!(reduced.text.as_deref(), Some("first\nsecond"));
}

/// #537: Anthropic returns `thinking` blocks whose text is the empty
/// string but which carry a signature. That is the opaque state wearing
/// the `Signed` shape, and the reduction must say so — no text, token
/// carried — rather than hand every renderer a `Some("")` to draw as a
/// heading over nothing. Whitespace is empty too.
#[test]
fn empty_text_signed_reasoning_reduces_to_opaque() {
    for text in ["", "  \n\t"] {
        let reduced = reduce_reasoning(&[AssistantPart::Reasoning(Reasoning {
            model: "claude-opus-5".to_string(),
            content: ReasoningContent::Signed {
                text: text.to_string(),
                token: serde_json::json!({
                    "type": "thinking",
                    "thinking": text,
                    "signature": "EqQBCkYIBxgC…",
                }),
            },
        })])
        .expect("a signed block is present, whatever its text");
        assert!(
            reduced.text.is_none(),
            "{text:?} is not working the model showed us; it must reduce to no text, got {:?}",
            reduced.text
        );
        assert!(
            reduced.has_opaque(),
            "…and the signature is still carried, because it is the content"
        );
    }
}

/// The degenerate case, decided rather than left to chance. A reasoning
/// part with no text and no token is still a part the provider returned
/// and the log carries, so it reduces to `Some` with nothing in it — the
/// *empty* state — not to `None`, which would say the turn never
/// reasoned (I7).
#[test]
fn empty_plain_reasoning_is_present_not_absent() {
    let reduced = reduce_reasoning(&[AssistantPart::Reasoning(Reasoning {
        model: "m".to_string(),
        content: ReasoningContent::Plain {
            text: String::new(),
        },
    })])
    .expect("a reasoning part with nothing in it is still a reasoning part");
    assert_eq!(
        reduced,
        crate::transcript::TurnReasoning {
            text: None,
            opaque: None,
        },
        "nothing to read and nothing carried — and neither field may pretend otherwise"
    );
}

/// An empty part beside a readable one contributes nothing to the join:
/// the operator gets the working, not a leading blank line.
#[test]
fn empty_reasoning_parts_do_not_pad_the_join() {
    let part = |text: &str| {
        AssistantPart::Reasoning(Reasoning {
            model: "m".to_string(),
            content: ReasoningContent::Plain {
                text: text.to_string(),
            },
        })
    };
    let reduced = reduce_reasoning(&[part(""), part("worked it out")]).expect("present");
    assert_eq!(reduced.text.as_deref(), Some("worked it out"));
}

/// #447: subject leaf, schema id and projection `event_type` are three
/// spellings of one name and are minted together. They are also easy
/// to desync later, so they are pinned here as a triple.
#[test]
fn llm_failure_subject_schema_and_type_agree() {
    let payload = EventPayload::LlmFailure(LlmFailurePayload {
        round: 3,
        call_id: Uuid::now_v7(),
        model: "claude-haiku".to_string(),
        error_kind: LlmErrorKind::RateLimited,
        error_message: "429".to_string(),
        duration_ms: 4_200,
        usage: None,
        origin: LlmCallOrigin::default(),
        error_message_withheld: None,
    });
    assert_eq!(
        payload.subject("researcher"),
        "fq.agent.researcher.llm.failure"
    );
    assert_eq!(payload.schema_id(), "factor-q/llm_failure@1");
    assert_eq!(payload.event_type(), "llm_failure");
    // Sibling of llm.response, so the existing wildcard still reaches it.
    assert!(
        payload
            .subject("researcher")
            .starts_with("fq.agent.researcher.llm.")
    );
}

/// `None` is not zero, on the wire as well as in the type: an unknown
/// usage is *absent*, not a zeroed `TokenUsage` that a reader would
/// take for "the provider billed nothing".
#[test]
fn llm_failure_omits_usage_when_unknown() {
    let payload = EventPayload::LlmFailure(LlmFailurePayload {
        round: 1,
        call_id: Uuid::now_v7(),
        model: "claude-haiku".to_string(),
        error_kind: LlmErrorKind::RequestFailed,
        error_message: "connection reset".to_string(),
        duration_ms: 10,
        usage: None,
        origin: LlmCallOrigin::default(),
        error_message_withheld: None,
    });
    let json = serde_json::to_value(&payload).unwrap();
    assert!(
        json["payload"].get("usage").is_none(),
        "unknown usage must be absent, not zeroed: {json}"
    );

    // And a recoverable one survives the round trip intact.
    let priced = EventPayload::LlmFailure(LlmFailurePayload {
        round: 1,
        call_id: Uuid::now_v7(),
        model: "claude-haiku".to_string(),
        error_kind: LlmErrorKind::EmptyResponse,
        error_message: "empty".to_string(),
        duration_ms: 10,
        usage: Some(TokenUsage {
            input_tokens: 1_200,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cache_write_5m_tokens: None,
            cache_write_1h_tokens: None,
            reasoning_tokens: None,
        }),
        origin: LlmCallOrigin::default(),
        error_message_withheld: None,
    });
    let wire = serde_json::to_string(&priced).unwrap();
    let back: EventPayload = serde_json::from_str(&wire).unwrap();
    let EventPayload::LlmFailure(p) = back else {
        panic!("wrong variant");
    };
    assert_eq!(p.usage.map(|u| u.input_tokens), Some(1_200));
    assert_eq!(p.error_kind, LlmErrorKind::EmptyResponse);
}

/// The forward-compatibility landing pad: an `event_type` this binary
/// has never heard of parses as `Unknown` instead of failing the whole
/// event. Without it, every new event type breaks every deployed
/// consumer for the length of the mixed-version window.
#[test]
fn unknown_event_type_parses_instead_of_failing() {
    let from_the_future = json!({
        "envelope": {
            "schema_version": SCHEMA_VERSION,
            "event_id": Uuid::now_v7(),
            "trace_id": Uuid::now_v7(),
            "agent_id": "researcher",
            "invocation_id": Uuid::now_v7(),
            "schema_id": "factor-q/telepathy@1",
            "timestamp": "2026-08-05T00:00:00Z"
        },
        "payload": {
            "event_type": "telepathy",
            "payload": { "thought": "a field no version of this binary knows" }
        }
    });

    let event: Event = serde_json::from_value(from_the_future).expect("unknown tag must not fail");
    assert!(matches!(event.payload, EventPayload::Unknown));
    // The envelope survives intact — which is the point: an old
    // consumer can still see whose invocation this was and when.
    assert_eq!(event.envelope.agent_id, "researcher");
}

/// The escape hatch must not swallow a *known* type whose payload is
/// malformed. A `triggered` event missing its config snapshot is a
/// real error, not an unknown event.
#[test]
fn malformed_known_payload_still_fails() {
    let broken = json!({
        "envelope": {
            "schema_version": SCHEMA_VERSION,
            "event_id": Uuid::now_v7(),
            "trace_id": Uuid::now_v7(),
            "agent_id": "researcher",
            "invocation_id": Uuid::now_v7(),
            "schema_id": "factor-q/triggered@1",
            "timestamp": "2026-08-05T00:00:00Z"
        },
        "payload": {
            "event_type": "triggered",
            "payload": { "trigger_source": "manual" }
        }
    });
    assert!(serde_json::from_value::<Event>(broken).is_err());
}

#[test]
fn tool_call_id_round_trips_as_bare_string() {
    let id = ToolCallId::new("toolu_01ABC").unwrap();
    let json = serde_json::to_string(&id).unwrap();
    assert_eq!(json, "\"toolu_01ABC\"");
    let parsed: ToolCallId = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed, id);
}

#[test]
fn tool_call_id_rejects_empty_input() {
    assert!(ToolCallId::new("").is_err());
}

#[test]
fn tool_call_id_deserialise_rejects_empty_string() {
    // Wire-boundary check: an event arriving with an empty
    // tool_call_id fails to parse rather than landing in the
    // runtime where downstream code assumes non-empty.
    let result: Result<ToolCallId, _> = serde_json::from_str("\"\"");
    assert!(result.is_err());
}

#[test]
fn event_with_parent_sets_envelope_field() {
    let invocation_id = Uuid::now_v7();
    let event = Event::new(
        AgentId::new("agent").unwrap(),
        invocation_id,
        EventPayload::LlmDispatched(LlmDispatchedPayload {
            call_id: Uuid::now_v7(),
            model: "m".to_string(),
        }),
    );
    let parent = Uuid::now_v7();
    let event = event.with_parent(parent);
    assert_eq!(event.envelope.parent_event_id, Some(parent));
}

#[test]
fn system_events_have_null_parent() {
    // Resolved decision from step 2 of the envelope-refactor
    // plan: SystemStartup, SystemRecovery, SystemShutdown,
    // SystemTaskFailed are not part of any invocation chain.
    let runtime_id = Uuid::now_v7();
    let cases = vec![
        EventPayload::SystemStartup(SystemStartupPayload {
            runtime_id,
            version: String::new(),
            nats_url: String::new(),
            agents_loaded: 0,
            pricing_entries: 0,
            pricing_table: None,
        }),
        EventPayload::SystemShutdown(SystemShutdownPayload {
            runtime_id,
            reason: String::new(),
            clean: true,
        }),
        EventPayload::SystemTaskFailed(SystemTaskFailedPayload {
            runtime_id,
            task_name: String::new(),
            error_message: String::new(),
        }),
        EventPayload::SystemRecovery(SystemRecoveryPayload {
            runtime_id,
            worker_id: String::new(),
            safe_resume: 0,
            safe_replay: 0,
            ambiguous: 0,
            total: 0,
        }),
    ];
    for p in cases {
        let event = Event::system(runtime_id, p);
        assert!(
            event.envelope.parent_event_id.is_none(),
            "system events must not chain to a parent: schema_id={}",
            event.envelope.schema_id
        );
    }
}

#[test]
fn event_with_cost_sets_envelope_cost() {
    let invocation_id = Uuid::now_v7();
    let event = Event::new(
        AgentId::new("agent").unwrap(),
        invocation_id,
        EventPayload::LlmResponse(LlmResponsePayload {
            round: 0,
            origin: LlmCallOrigin::AgentTurn,
            call_id: Uuid::now_v7(),
            parts: vec![],
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
            parts_withheld: None,
        }),
    );
    let cost = CostMetadata {
        call_id: Uuid::now_v7(),
        model: "claude-haiku".to_string(),
        input_tokens: 100,
        output_tokens: 50,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        input_cost: 0.0001,
        output_cost: 0.0005,
        total_cost: 0.0006,
        cumulative_invocation_cost: 0.0006,
        cumulative_agent_cost: 0.0006,
        origin: LlmCallOrigin::AgentTurn,
        reasoning_tokens: None,
        reported_cost: None,
        pricing_table: None,
    };
    let event = event.with_cost(cost.clone());
    assert_eq!(event.envelope.cost.as_ref(), Some(&cost));
}

#[test]
fn cost_metadata_round_trips_on_envelope() {
    let invocation_id = Uuid::now_v7();
    let cost = CostMetadata {
        call_id: Uuid::now_v7(),
        model: "m".to_string(),
        input_tokens: 1,
        output_tokens: 2,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        input_cost: 0.1,
        output_cost: 0.2,
        total_cost: 0.3,
        cumulative_invocation_cost: 0.3,
        cumulative_agent_cost: 0.3,
        origin: LlmCallOrigin::AgentTurn,
        reasoning_tokens: None,
        reported_cost: None,
        pricing_table: None,
    };
    let event = Event::new(
        AgentId::new("agent").unwrap(),
        invocation_id,
        EventPayload::LlmResponse(LlmResponsePayload {
            round: 0,
            origin: LlmCallOrigin::AgentTurn,
            call_id: Uuid::now_v7(),
            parts: vec![AssistantPart::Text {
                text: "ok".to_string(),
            }],
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
            parts_withheld: None,
        }),
    )
    .with_cost(cost.clone());
    let json = serde_json::to_string(&event).unwrap();
    let parsed: Event = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.envelope.cost.as_ref(), Some(&cost));
}

#[test]
fn envelope_cost_omits_when_none() {
    let invocation_id = Uuid::now_v7();
    let event = Event::new(
        AgentId::new("agent").unwrap(),
        invocation_id,
        EventPayload::LlmResponse(LlmResponsePayload {
            round: 0,
            origin: LlmCallOrigin::AgentTurn,
            call_id: Uuid::now_v7(),
            parts: vec![],
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
            parts_withheld: None,
        }),
    );
    let json = serde_json::to_value(&event).unwrap();
    let envelope = json.get("envelope").expect("envelope present");
    assert!(envelope.get("cost").is_none());
}

#[test]
fn event_annotate_inserts_key() {
    let invocation_id = Uuid::now_v7();
    let event = Event::new(
        AgentId::new("agent").unwrap(),
        invocation_id,
        EventPayload::Triggered(TriggeredPayload {
            trigger_id: None,
            trigger_source: TriggerSource::Manual,
            trigger_subject: None,
            trigger_payload: json!({}),
            config_snapshot: ConfigSnapshot {
                name: "t".to_string(),
                model: "m".to_string(),
                system_prompt: String::new(),
                tools: vec![],
                sandbox: SandboxSnapshot::default(),
                budget: None,
                ..Default::default()
            },
        }),
    )
    .annotate(annotation_keys::NOTES, json!("hello"))
    .annotate(annotation_keys::CONFIDENCE, json!(0.7));
    assert_eq!(
        event.annotations.0.get(annotation_keys::NOTES),
        Some(&json!("hello"))
    );
    assert_eq!(
        event.annotations.0.get(annotation_keys::CONFIDENCE),
        Some(&json!(0.7))
    );
}

#[test]
fn event_annotate_replaces_existing_key() {
    let invocation_id = Uuid::now_v7();
    let event = Event::new(
        AgentId::new("agent").unwrap(),
        invocation_id,
        EventPayload::LlmDispatched(LlmDispatchedPayload {
            call_id: Uuid::now_v7(),
            model: "m".to_string(),
        }),
    )
    .annotate(annotation_keys::NOTES, json!("first"))
    .annotate(annotation_keys::NOTES, json!("second"));
    assert_eq!(
        event.annotations.0.get(annotation_keys::NOTES),
        Some(&json!("second"))
    );
    assert_eq!(event.annotations.0.len(), 1);
}

#[test]
fn unknown_annotation_keys_permitted() {
    // The registry is advisory; arbitrary keys are still legal.
    let invocation_id = Uuid::now_v7();
    let event = Event::new(
        AgentId::new("agent").unwrap(),
        invocation_id,
        EventPayload::LlmDispatched(LlmDispatchedPayload {
            call_id: Uuid::now_v7(),
            model: "m".to_string(),
        }),
    )
    .annotate("my_custom_key", json!({"shape": "blob"}));
    assert!(event.annotations.0.contains_key("my_custom_key"));
}

#[test]
fn well_known_annotation_keys_are_constants() {
    assert_eq!(annotation_keys::NOTES, "notes");
    assert_eq!(annotation_keys::CONFIDENCE, "confidence");
    assert_eq!(annotation_keys::REASONING, "reasoning");
    assert_eq!(annotation_keys::SOURCES_CONSIDERED, "sources_considered");
    assert_eq!(annotation_keys::FLAGS, "flags");
}

#[test]
fn consumer_view_strips_annotations_round_trip() {
    // Step 4 acceptance test: an event with payload + two
    // annotations serialises via for_consumer_context with
    // envelope and payload but no annotations field.
    let invocation_id = Uuid::now_v7();
    let event = Event::new(
        AgentId::new("agent").unwrap(),
        invocation_id,
        EventPayload::LlmResponse(LlmResponsePayload {
            round: 0,
            origin: LlmCallOrigin::AgentTurn,
            call_id: Uuid::now_v7(),
            parts: vec![AssistantPart::Text {
                text: "hello".to_string(),
            }],
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
            parts_withheld: None,
        }),
    )
    .annotate(annotation_keys::NOTES, json!("thinking aloud"))
    .annotate(annotation_keys::CONFIDENCE, json!(0.9));

    let view = event.for_consumer_context();
    let json = serde_json::to_value(&view).unwrap();
    assert!(json.get("envelope").is_some(), "envelope present");
    assert!(json.get("payload").is_some(), "payload present");
    assert!(
        json.get("annotations").is_none(),
        "annotations must be stripped from consumer view"
    );
    // Original event still has the annotations — the barrier is
    // a serialisation property of the view, not a mutation of
    // the source.
    assert_eq!(event.annotations.0.len(), 2);
}

#[test]
fn consumer_view_serialises_without_annotations_field_even_with_annotations() {
    // Same property as above, but with the most common attack
    // path: a producer trying to smuggle a reasoning trace
    // through the consumer barrier.
    let invocation_id = Uuid::now_v7();
    let event = Event::new(
        AgentId::new("producer").unwrap(),
        invocation_id,
        EventPayload::LlmResponse(LlmResponsePayload {
            round: 0,
            origin: LlmCallOrigin::AgentTurn,
            call_id: Uuid::now_v7(),
            parts: vec![AssistantPart::Text {
                text: "answer: 42".to_string(),
            }],
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
            parts_withheld: None,
        }),
    )
    .annotate(
        annotation_keys::REASONING,
        json!("I tried 41, then 42, and decided 42"),
    );

    let view = event.for_consumer_context();
    let serialised = serde_json::to_string(&view).unwrap();
    // Assert on the annotation's *value*, not on the substring
    // "reasoning". The payload legitimately carries `usage.
    // reasoning_tokens` — a cost figure, not a trace — and a name-based
    // check cannot tell the two apart. What must never appear is the
    // trace itself.
    assert!(
        !serialised.contains("I tried 41"),
        "reasoning trace must not leak through consumer view"
    );
    assert!(
        !serialised.contains("\"annotations\""),
        "the annotations layer must not appear at all"
    );
    assert!(
        !serialised.contains("I tried 41"),
        "annotation value must not leak through consumer view"
    );
}

#[test]
fn event_with_parent_round_trips_through_serde() {
    let invocation_id = Uuid::now_v7();
    let parent = Uuid::now_v7();
    let event = Event::new(
        AgentId::new("agent").unwrap(),
        invocation_id,
        EventPayload::ToolDispatched(ToolDispatchedPayload {
            tool_call_id: crate::events::ToolCallId::new("tc").unwrap(),
            tool_name: "t".to_string(),
        }),
    )
    .with_parent(parent);
    let json = serde_json::to_string(&event).unwrap();
    let parsed: Event = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.envelope.parent_event_id, Some(parent));
}

#[test]
fn schema_id_for_every_payload_variant() {
    // Exhaustive check that every payload variant resolves to a
    // non-empty `factor-q/<name>@<v>` schema_id. The match in
    // `schema_id_for` is exhaustive, so adding a new payload
    // variant without a schema_id mapping will fail to compile.
    let inv = Uuid::now_v7();
    let cases: Vec<EventPayload> = vec![
        EventPayload::Triggered(TriggeredPayload {
            trigger_id: None,
            trigger_source: TriggerSource::Manual,
            trigger_subject: None,
            trigger_payload: json!({}),
            config_snapshot: ConfigSnapshot {
                name: "t".into(),
                model: "m".into(),
                system_prompt: String::new(),
                tools: vec![],
                sandbox: SandboxSnapshot::default(),
                budget: None,
                ..Default::default()
            },
        }),
        EventPayload::LlmRequest(LlmRequestPayload {
            origin: LlmCallOrigin::AgentTurn,
            call_id: inv,
            model: "m".into(),
            messages: vec![],
            tools_available: vec![],
            request_params: RequestParams {
                effort: None,
                temperature: None,
                max_tokens: None,
            },
        }),
        EventPayload::LlmDispatched(LlmDispatchedPayload {
            call_id: inv,
            model: "m".into(),
        }),
        EventPayload::LlmResponse(LlmResponsePayload {
            round: 0,
            origin: LlmCallOrigin::AgentTurn,
            call_id: inv,
            parts: vec![],
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
            parts_withheld: None,
        }),
        EventPayload::ToolCall(ToolCallPayload {
            round: 0,
            tool_call_id: crate::events::ToolCallId::new("tc").unwrap(),
            tool_name: "n".into(),
            parameters: json!({}),
        }),
        EventPayload::ToolDispatched(ToolDispatchedPayload {
            tool_call_id: crate::events::ToolCallId::new("tc").unwrap(),
            tool_name: "n".into(),
        }),
        EventPayload::ToolResult(ToolResultPayload {
            round: 0,
            tool_name: String::new(),
            tool_call_id: crate::events::ToolCallId::new("tc").unwrap(),
            output: String::new(),
            is_error: false,
            error_kind: None,
            duration_ms: 0,
        }),
        EventPayload::Completed(CompletedPayload {
            task_status: TaskStatus::default(),
            result_summary: None,
            total_llm_calls: 0,
            total_tool_calls: 0,
            total_cost: 0.0,
            total_duration_ms: 0,
        }),
        EventPayload::Failed(FailedPayload {
            error_kind: FailureKind::RuntimeError,
            error_message: String::new(),
            phase: FailurePhase::Setup,
            partial_totals: InvocationTotals::default(),
            detail: None,
        }),
        EventPayload::InvocationAmbiguous(InvocationAmbiguousPayload {
            stuck_entity: "tool_dispatch".into(),
            stuck_call_id: "tc".into(),
            note: String::new(),
        }),
        EventPayload::InvocationStuck(crate::events::InvocationStuckPayload {
            last_step_at_ms: 0,
            stuck_after_ms: 0,
            phase: String::new(),
            step_index: 0,
        }),
        EventPayload::InvocationDeferred(crate::events::InvocationDeferredPayload {
            reason: crate::events::DeferralReason::RateLimited,
            model: String::new(),
            retry_after_ms: 0,
        }),
        EventPayload::InvocationEndingHeld(held_ending(None)),
        EventPayload::SystemStartup(SystemStartupPayload {
            runtime_id: inv,
            version: String::new(),
            nats_url: String::new(),
            agents_loaded: 0,
            pricing_entries: 0,
            pricing_table: None,
        }),
        EventPayload::SystemShutdown(SystemShutdownPayload {
            runtime_id: inv,
            reason: String::new(),
            clean: true,
        }),
        EventPayload::SystemTaskFailed(SystemTaskFailedPayload {
            runtime_id: inv,
            task_name: String::new(),
            error_message: String::new(),
        }),
        EventPayload::SystemRecovery(SystemRecoveryPayload {
            runtime_id: inv,
            worker_id: String::new(),
            safe_resume: 0,
            safe_replay: 0,
            ambiguous: 0,
            total: 0,
        }),
        EventPayload::WorkerHeartbeat(WorkerHeartbeatPayload {
            worker_id: crate::worker::WorkerId::new("w").unwrap(),
            last_step_at_ms: None,
        }),
        EventPayload::WorkerOrphaned(WorkerOrphanedPayload {
            worker_id: crate::worker::WorkerId::new("w").unwrap(),
            last_heartbeat_ms: 0,
        }),
        EventPayload::McpServerLog(McpServerLogPayload {
            server: String::new(),
            level: String::new(),
            logger: None,
            data: serde_json::Value::Null,
        }),
        EventPayload::OperatorSignal(crate::events::OperatorSignalPayload::alert(
            crate::events::SignalKind::registered(
                crate::events::operator_signal::kinds::PRICING_STALE,
            ),
            String::new(),
        )),
    ];
    for payload in cases {
        let id = schema_id_for(&payload);
        assert!(
            id.starts_with("factor-q/") && id.ends_with("@1"),
            "schema_id_for produced {id:?}"
        );
    }
}

/// **An unreported split and a reported zero are different facts on
/// the wire** (#536). `None` is absent from the JSON; `Some(0)` is a
/// literal `0`; and each reads back as itself. A reader that collapsed
/// the two would make every Anthropic call — which never reports a
/// split — look like a model that did no thinking.
#[test]
fn reasoning_tokens_keep_unreported_apart_from_zero_on_the_wire() {
    let unreported = TokenUsage {
        input_tokens: 1,
        output_tokens: 2,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        cache_write_5m_tokens: None,
        cache_write_1h_tokens: None,
        reasoning_tokens: None,
    };
    let reported_zero = TokenUsage {
        reasoning_tokens: Some(0),
        ..unreported
    };

    let unreported_json = serde_json::to_value(unreported).unwrap();
    let zero_json = serde_json::to_value(reported_zero).unwrap();
    assert!(
        unreported_json.get("reasoning_tokens").is_none(),
        "an unreported split is absent, not zero: {unreported_json}"
    );
    assert_eq!(zero_json["reasoning_tokens"], json!(0));

    let back: TokenUsage = serde_json::from_value(unreported_json).unwrap();
    assert_eq!(back.reasoning_tokens, None);
    let back: TokenUsage = serde_json::from_value(zero_json).unwrap();
    assert_eq!(back.reasoning_tokens, Some(0));

    // The same on the cost record, which is what the projection reads.
    let cost = CostMetadata {
        call_id: Uuid::now_v7(),
        model: "m".to_string(),
        input_tokens: 1,
        output_tokens: 2,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        input_cost: 0.1,
        output_cost: 0.2,
        total_cost: 0.3,
        cumulative_invocation_cost: 0.3,
        cumulative_agent_cost: 0.3,
        origin: LlmCallOrigin::AgentTurn,
        reasoning_tokens: None,
        reported_cost: None,
        pricing_table: None,
    };
    let unreported_json = serde_json::to_value(&cost).unwrap();
    assert!(
        unreported_json.get("reasoning_tokens").is_none(),
        "the cost record omits an unreported split too: {unreported_json}"
    );
    let zero_json = serde_json::to_value(CostMetadata {
        reasoning_tokens: Some(0),
        ..cost
    })
    .unwrap();
    assert_eq!(zero_json["reasoning_tokens"], json!(0));
    let back: CostMetadata = serde_json::from_value(unreported_json).unwrap();
    assert_eq!(back.reasoning_tokens, None);
    let back: CostMetadata = serde_json::from_value(zero_json).unwrap();
    assert_eq!(back.reasoning_tokens, Some(0));
}

/// **A provider's reported cost is a separate figure from the computed
/// one, and its absence is not zero.** OpenRouter reports what it billed
/// as `usage.cost`; the native wires report nothing. On the cost record
/// the first is a literal number, the second an absent key, and each
/// reads back as itself — while `total_cost` is the table's figure in
/// both cases, because that is the number budgets are enforced on.
#[test]
fn reported_cost_rides_the_cost_record_and_is_absent_when_unreported() {
    let unreported = CostMetadata {
        call_id: Uuid::now_v7(),
        model: "openai/gpt-4o-mini".to_string(),
        input_tokens: 100,
        output_tokens: 20,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        reasoning_tokens: None,
        input_cost: 0.000015,
        output_cost: 0.000012,
        total_cost: 0.000027,
        cumulative_invocation_cost: 0.000027,
        cumulative_agent_cost: 0.000027,
        origin: LlmCallOrigin::default(),
        reported_cost: None,
        pricing_table: None,
    };
    let reported = CostMetadata {
        reported_cost: Some(0.0000285),
        pricing_table: None,
        ..unreported.clone()
    };

    let unreported_json = serde_json::to_value(&unreported).unwrap();
    let reported_json = serde_json::to_value(&reported).unwrap();
    assert!(
        unreported_json.get("reported_cost").is_none(),
        "an unreported cost is absent, not zero: {unreported_json}"
    );
    assert_eq!(reported_json["reported_cost"], json!(0.0000285));
    // The computed figure is untouched by the reported one.
    assert_eq!(reported_json["total_cost"], unreported_json["total_cost"]);

    let back: CostMetadata = serde_json::from_value(unreported_json).unwrap();
    assert_eq!(back.reported_cost, None);
    let back: CostMetadata = serde_json::from_value(reported_json).unwrap();
    assert_eq!(back.reported_cost, Some(0.0000285));
}

// ------------------------------------------------------------------
// The wire boundary (#409): the version is read before the shape, so
// "a version this build does not read" and "not an event at all" are
// two errors, not one.
// ------------------------------------------------------------------

/// A current-version event as the serialisers write it, as JSON so a
/// test can bend one field at a time.
fn wire_fixture() -> serde_json::Value {
    let event = Event::new(
        AgentId::new("researcher").unwrap(),
        Uuid::now_v7(),
        EventPayload::Completed(CompletedPayload {
            task_status: TaskStatus::Success,
            result_summary: Some("done".to_string()),
            total_llm_calls: 1,
            total_tool_calls: 0,
            total_cost: 0.001,
            total_duration_ms: 10,
        }),
    );
    serde_json::to_value(&event).unwrap()
}

/// The same bytes minus the version field are malformed; the same
/// bytes with a version this build does not read are unsupported. The
/// two must never collapse into one another: a consumer acks the first
/// and halts on the second.
#[test]
fn the_boundary_tells_an_unsupported_version_from_malformed_bytes() {
    let current = wire_fixture();
    let event_id = current["envelope"]["event_id"]
        .as_str()
        .unwrap()
        .to_string();
    Event::from_wire(current.to_string().as_bytes())
        .expect("the current version parses through the boundary");

    let mut older = current.clone();
    older["envelope"]["schema_version"] = json!(2);
    match Event::from_wire(older.to_string().as_bytes()) {
        Err(EventParseError::UnsupportedSchemaVersion {
            found,
            supported,
            event_id: found_id,
        }) => {
            assert_eq!(found, 2);
            assert_eq!(supported, SUPPORTED_SCHEMA_VERSIONS);
            assert_eq!(supported, &[SCHEMA_VERSION]);
            assert_eq!(
                found_id.as_deref(),
                Some(event_id.as_str()),
                "the id is read by name so the message can be found on the stream"
            );
        }
        other => panic!("a version this build does not read is unsupported, got {other:?}"),
    }

    let mut versionless = current.clone();
    versionless["envelope"]
        .as_object_mut()
        .unwrap()
        .remove("schema_version");
    assert!(
        matches!(
            Event::from_wire(versionless.to_string().as_bytes()),
            Err(EventParseError::Malformed(_))
        ),
        "no version anywhere is not an event in any version"
    );
}

/// The version is read *first*: an older envelope whose body happens
/// to parse against the current types is still refused, and an older
/// envelope whose body is garbage is refused for its version, not for
/// its body. Without this a v2 event with a serde-compatible payload
/// would project silently, which is the loss this boundary exists to
/// stop.
#[test]
fn the_version_is_read_before_the_shape() {
    let mut older = wire_fixture();
    older["envelope"]["schema_version"] = json!(2);
    older["payload"] = json!({"event_type": "completed", "payload": "not an object"});
    assert!(
        matches!(
            Event::from_wire(older.to_string().as_bytes()),
            Err(EventParseError::UnsupportedSchemaVersion { found: 2, .. })
        ),
        "an unsupported version is refused before its body is looked at"
    );

    let mut current_bad_body = wire_fixture();
    current_bad_body["payload"] = json!({"event_type": "completed", "payload": "not an object"});
    assert!(
        matches!(
            Event::from_wire(current_bad_body.to_string().as_bytes()),
            Err(EventParseError::Malformed(_))
        ),
        "a supported version with a body that does not match its shape is malformed"
    );
}

/// v1 kept the version at the top level — the `envelope` object came
/// with v2 — and it is still refused for its version rather than
/// reported as malformed, because a v1 replay is the same class of
/// loss as a v2 one.
#[test]
fn a_v1_flat_envelope_is_refused_by_version() {
    let v1 = json!({
        "schema_version": 1,
        "event_id": "01890000-0000-7000-8000-000000000001",
        "timestamp": "2026-01-02T03:04:05Z",
        "agent_id": "researcher",
        "invocation_id": "01890000-0000-7000-8000-000000000002",
        "event_type": "completed",
        "payload": {"total_llm_calls": 1}
    });
    match Event::from_wire(v1.to_string().as_bytes()) {
        Err(EventParseError::UnsupportedSchemaVersion {
            found, event_id, ..
        }) => {
            assert_eq!(found, 1);
            assert_eq!(
                event_id.as_deref(),
                Some("01890000-0000-7000-8000-000000000001")
            );
        }
        other => panic!("a v1 event is unsupported, got {other:?}"),
    }
}

/// Bytes that are not JSON, and JSON that is not an object, are
/// malformed — the existing parse error, wrapped.
#[test]
fn bytes_that_are_not_an_event_are_malformed() {
    let cases: [&[u8]; 4] = [b"not json", b"[1, 2, 3]", b"\"a string\"", b"{}"];
    for bytes in cases {
        assert!(
            matches!(Event::from_wire(bytes), Err(EventParseError::Malformed(_))),
            "{:?} is malformed",
            String::from_utf8_lossy(bytes)
        );
    }
}

/// The runtime writes exactly the version it reads: a bump to one
/// without the other would refuse the runtime's own events.
#[test]
fn the_written_version_is_a_supported_one() {
    assert!(SUPPORTED_SCHEMA_VERSIONS.contains(&SCHEMA_VERSION));
}

/// The version probe on its own (#648): it answers the version and
/// nothing else — the same version `from_wire` decides on, from either
/// place it has lived, with the body unexamined — and `None` for bytes
/// that declare none, so a reader probing history by sequence can tell
/// "a version" from "not an event" without parsing a shape.
#[test]
fn declared_schema_version_reads_the_version_wherever_it_lives_and_nothing_else() {
    let current = wire_fixture();
    assert_eq!(
        declared_schema_version(current.to_string().as_bytes()),
        Some(SCHEMA_VERSION)
    );

    let mut older = current.clone();
    older["envelope"]["schema_version"] = json!(2);
    older["payload"] = json!("not a body in any version");
    assert_eq!(
        declared_schema_version(older.to_string().as_bytes()),
        Some(2),
        "the body is not examined: an unreadable body still has a version"
    );

    let v1 = json!({"schema_version": 1, "event_id": "x", "event_type": "cost"});
    assert_eq!(
        declared_schema_version(v1.to_string().as_bytes()),
        Some(1),
        "v1 kept the version at the top level"
    );

    let mut versionless = current.clone();
    versionless["envelope"]
        .as_object_mut()
        .unwrap()
        .remove("schema_version");
    for bytes in [
        versionless.to_string().as_bytes(),
        b"not json",
        b"[1, 2, 3]",
        b"{}",
    ] {
        assert_eq!(
            declared_schema_version(bytes),
            None,
            "{:?} declares no version",
            String::from_utf8_lossy(bytes)
        );
    }
}

/// Every payload has a kind, the kinds are distinct, and the kind of
/// an event is its type: the corpus test in `fq-runtime` leans on this
/// to ask whether every type is covered.
#[test]
fn every_payload_has_a_kind_and_the_kinds_are_distinct() {
    use strum::IntoEnumIterator;
    let kinds: Vec<EventKind> = EventKind::iter().collect();
    let distinct: std::collections::BTreeSet<EventKind> = kinds.iter().copied().collect();
    assert_eq!(kinds.len(), distinct.len());
    assert!(kinds.contains(&EventKind::Unknown));
    let event: Event = serde_json::from_value(wire_fixture()).unwrap();
    assert_eq!(EventKind::from(&event.payload), EventKind::Completed);
}

// ------------------------------------------------------------------
// The failure detail (#952): the typed facts behind a `failed`, and no
// key at all when there are none.
// ------------------------------------------------------------------

/// A `failed` event as the runner writes one, with or without a detail.
fn failed_event(detail: Option<FailureDetail>) -> Event {
    Event::new(
        AgentId::new("researcher").unwrap(),
        Uuid::now_v7(),
        EventPayload::Failed(FailedPayload {
            error_kind: FailureKind::RuntimeError,
            error_message: "event too large for the broker".to_string(),
            phase: FailurePhase::LlmRequest,
            partial_totals: InvocationTotals::default(),
            detail,
        }),
    )
}

fn failed_detail(event: Event) -> Option<FailureDetail> {
    match event.payload {
        EventPayload::Failed(payload) => payload.detail,
        other => panic!("expected a failed payload, got {}", other.event_type()),
    }
}

/// Without a detail there is no `detail` key — not a `null` — so a
/// `failed` with none is the same bytes it was before the field
/// existed, and the absent key reads back as no detail.
#[test]
fn a_failed_event_without_a_detail_has_no_detail_key() {
    let wire = serde_json::to_value(failed_event(None)).unwrap();
    // The path names the payload, so the absence below is not a miss:
    // a wrong path would read `Null`, which has no `detail` key either.
    assert_eq!(wire["payload"]["payload"]["error_kind"], "runtime_error");
    assert!(
        wire["payload"]["payload"].get("detail").is_none(),
        "no detail must mean no key: {wire}"
    );
    let back: Event = serde_json::from_value(wire).unwrap();
    assert_eq!(failed_detail(back), None);
}

/// A detail survives the round trip, in the documented shape: tagged by
/// `kind`, the event named by its own `event_type`, sizes as integers.
/// The size is past `u32::MAX` on purpose: it is a byte count, and a
/// narrower field would not hold it.
#[test]
fn a_failed_event_round_trips_its_detail() {
    let detail = FailureDetail::PayloadTooLarge {
        event_type: EventKind::LlmRequest,
        size_bytes: 5_000_000_000,
        limit_bytes: 1_048_576,
    };
    let wire = serde_json::to_value(failed_event(Some(detail.clone()))).unwrap();
    assert_eq!(
        wire["payload"]["payload"]["detail"],
        json!({
            "kind": "payload_too_large",
            "event_type": "llm_request",
            "size_bytes": 5_000_000_000u64,
            "limit_bytes": 1_048_576u64,
        })
    );
    let back: Event = serde_json::from_value(wire).unwrap();
    assert_eq!(failed_detail(back), Some(detail));
}

/// The event a detail names may be a type this build has never heard
/// of: a newer daemon reporting on a type it added. The name reads as
/// [`EventKind::Unknown`], the landing pad the payload's own tag has,
/// and the `failed` event carrying it still reads.
#[test]
fn a_detail_naming_an_event_type_this_build_lacks_still_reads() {
    let mut wire = serde_json::to_value(failed_event(Some(FailureDetail::PayloadTooLarge {
        event_type: EventKind::ToolResult,
        size_bytes: 2_000_000,
        limit_bytes: 1_048_576,
    })))
    .unwrap();
    wire["payload"]["payload"]["detail"]["event_type"] = json!("telepathy");
    let back: Event = serde_json::from_value(wire).expect("an unknown event type must not fail");
    assert_eq!(
        failed_detail(back),
        Some(FailureDetail::PayloadTooLarge {
            event_type: EventKind::Unknown,
            size_bytes: 2_000_000,
            limit_bytes: 1_048_576,
        })
    );
}

/// A detail of a kind this build does not know — a newer build added it
/// — reads at the wire boundary as [`FailureDetail::Unknown`], and the
/// `failed` carrying it keeps its kind, phase and message. Only an
/// unknown *tag* degrades: a known kind with a field missing is still
/// refused as malformed, as a malformed known payload is.
#[test]
fn only_an_unknown_detail_kind_degrades_to_unknown() {
    let wire = serde_json::to_value(failed_event(Some(FailureDetail::PayloadTooLarge {
        event_type: EventKind::LlmRequest,
        size_bytes: 2_000_000,
        limit_bytes: 1_048_576,
    })))
    .unwrap();
    let with_detail = |detail: serde_json::Value| {
        let mut wire = wire.clone();
        wire["payload"]["payload"]["detail"] = detail;
        serde_json::to_vec(&wire).unwrap()
    };

    let newer = with_detail(json!({
        "kind": "budget_exceeded",
        "budget_usd": 0.5,
        "spent_usd": 0.512,
    }));
    let event = Event::from_wire(&newer).expect("an unknown detail kind must not fail the event");
    let EventPayload::Failed(payload) = event.payload else {
        panic!("an unknown detail kind must still read as a failed payload");
    };
    assert!(matches!(payload.error_kind, FailureKind::RuntimeError));
    assert!(matches!(payload.phase, FailurePhase::LlmRequest));
    assert_eq!(payload.error_message, "event too large for the broker");
    assert_eq!(payload.detail, Some(FailureDetail::Unknown));

    let malformed = with_detail(json!({"kind": "payload_too_large", "size_bytes": 1}));
    assert!(
        matches!(
            Event::from_wire(&malformed),
            Err(EventParseError::Malformed(_))
        ),
        "a known kind with a field missing is malformed, not unknown"
    );

    // What `Unknown` writes, if a reader ever re-serialises one: the tag
    // alone. The kind it stood for and its fields are gone.
    assert_eq!(
        serde_json::to_value(FailureDetail::Unknown).unwrap(),
        json!({"kind": "unknown"})
    );
}

// ------------------------------------------------------------------
// The archived state on the wire (#981): written as padded standard
// base64, and the integer array every earlier build wrote still read.
// ------------------------------------------------------------------

/// An archived payload carrying `state`.
fn archived_carrying(state: Vec<u8>) -> InvocationArchivedPayload {
    InvocationArchivedPayload {
        worker_id: crate::worker::WorkerId::new("worker-007").unwrap(),
        final_phase: "completed".to_string(),
        final_state_blob: state,
        started_at_ms: 1_700_000_000_000,
        terminal_at_ms: 1_700_000_001_000,
    }
}

/// An `invocation.archived` event carrying `state`.
fn archived_event_carrying(state: Vec<u8>) -> Event {
    Event::new(
        AgentId::new("researcher").unwrap(),
        Uuid::now_v7(),
        EventPayload::InvocationArchived(archived_carrying(state)),
    )
}

/// The payload's JSON with `blob` where the state goes, as a reader
/// can meet it on the wire.
fn archived_wire_with(blob: Value) -> Value {
    let mut wire = serde_json::to_value(archived_carrying(Vec::new())).unwrap();
    wire["final_state_blob"] = blob;
    wire
}

/// Every byte value once: 256 bytes, one more than a multiple of three,
/// so the text ends in two padding characters.
fn every_byte() -> Vec<u8> {
    (0..=u8::MAX).collect()
}

/// RFC 4648 section 4: the standard alphabet, with `+` and `/` for the
/// last two values, and `=` padding to a whole group of four.
#[test]
fn the_archived_state_is_written_as_padded_standard_base64() {
    for (state, text) in [
        (Vec::new(), ""),
        (b"f".to_vec(), "Zg=="),
        (b"fo".to_vec(), "Zm8="),
        (b"foo".to_vec(), "Zm9v"),
        (b"{}".to_vec(), "e30="),
        (vec![0xfb, 0xff, 0xbf], "+/+/"),
    ] {
        let wire = serde_json::to_value(archived_carrying(state.clone())).unwrap();
        assert_eq!(wire["final_state_blob"], json!(text), "{state:?}");
    }
}

/// The integer array is what builds before #981 wrote. This build
/// reads it and never writes it, whatever the state holds.
#[test]
fn the_writer_never_emits_the_integer_array() {
    for len in [0usize, 1, 2, 3, 255, 256, 4096] {
        let state: Vec<u8> = (0..len).map(|i| (i % 256) as u8).collect();
        let wire = serde_json::to_value(archived_event_carrying(state)).unwrap();
        let blob = &wire["payload"]["payload"]["final_state_blob"];
        assert!(blob.is_string(), "{len} bytes of state written as {blob}");
    }
}

#[test]
fn an_archived_state_written_by_this_build_reads_back_identical() {
    for state in [
        Vec::new(),
        b"{}".to_vec(),
        every_byte(),
        every_byte()[1..].to_vec(),
        every_byte()[2..].to_vec(),
        vec![0u8; 3 * 1024 + 2],
    ] {
        let bytes = serde_json::to_vec(&archived_event_carrying(state.clone())).unwrap();
        let event = Event::from_wire(&bytes).expect("this build reads what it writes");
        let EventPayload::InvocationArchived(read) = event.payload else {
            panic!("an archived event reads back as one");
        };
        assert_eq!(read.final_state_blob, state);
    }
}

proptest::proptest! {
    /// Any state at all, of any length: the bytes a reader gets back are
    /// the bytes the writer was given.
    #[test]
    fn any_archived_state_round_trips_through_the_wire(
        state in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..2048)
    ) {
        let bytes = serde_json::to_vec(&archived_event_carrying(state.clone())).unwrap();
        let event = Event::from_wire(&bytes).unwrap();
        let EventPayload::InvocationArchived(read) = event.payload else {
            panic!("an archived event reads back as one");
        };
        proptest::prop_assert_eq!(read.final_state_blob, state);
    }
}

/// What builds before #981 wrote, and what the event stream keeps for
/// its retention window (30 days by default) after an upgrade: the
/// state as a JSON array of integers. It reads as the same bytes, and
/// the event written again is the one this build would have written.
#[test]
fn an_archived_state_written_as_an_integer_array_still_reads() {
    let state = br#"{"phase":"completed"}"#.to_vec();
    for old in [state.clone(), Vec::new(), every_byte()] {
        let read: InvocationArchivedPayload =
            serde_json::from_value(archived_wire_with(json!(old))).expect("the old form reads");
        assert_eq!(read.final_state_blob, old);
    }

    let event = archived_event_carrying(state.clone());
    let mut wire = serde_json::to_value(&event).unwrap();
    wire["payload"]["payload"]["final_state_blob"] = json!(state);
    let read = Event::from_wire(&serde_json::to_vec(&wire).unwrap())
        .expect("the wire boundary admits the old form");
    let EventPayload::InvocationArchived(payload) = &read.payload else {
        panic!("the old form reads as an archived event");
    };
    assert_eq!(payload.final_state_blob, state);
    assert_eq!(
        serde_json::to_value(&read).unwrap(),
        serde_json::to_value(&event).unwrap(),
        "written again, the old form is the event this build writes"
    );
}

/// A state in neither form is a malformed payload: the event fails to
/// parse rather than reading as some other bytes.
///
/// The text is read strictly, as the writer writes it, so the near
/// misses a lenient decoder would take are refused too: text without
/// its padding, a last character whose unused bits are set (`Zh==`
/// would read as `f`, as `Zg==` does), the URL-safe alphabet, and
/// whitespace around the text. Each is here because a reader loosened
/// to take it passes every other test in this file.
#[test]
fn an_archived_state_in_neither_form_fails_the_event() {
    for blob in [
        json!("not base64!"),
        json!("Zg"),
        json!("Zh=="),
        json!("-_-_"),
        json!("Zm9v\n"),
        json!([256]),
        json!([-1]),
        json!([1.5]),
        json!(["1"]),
        json!(null),
        json!(7),
        json!({"bytes": [1]}),
    ] {
        let read =
            serde_json::from_value::<InvocationArchivedPayload>(archived_wire_with(blob.clone()));
        assert!(read.is_err(), "{blob} read as {:?}", read.unwrap());

        let mut wire = serde_json::to_value(archived_event_carrying(Vec::new())).unwrap();
        wire["payload"]["payload"]["final_state_blob"] = blob.clone();
        assert!(
            matches!(
                Event::from_wire(&serde_json::to_vec(&wire).unwrap()),
                Err(EventParseError::Malformed(_))
            ),
            "{blob}: a state in neither form is malformed"
        );
    }
    let err = serde_json::from_value::<InvocationArchivedPayload>(archived_wire_with(json!(7)))
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("base64"),
        "the error names what was expected: {err}"
    );
}

/// An `invocation.archived` as a production daemon writes it: the worker
/// id a UUID, as the daemon mints it, a parent event, and a timestamp to
/// the nanosecond, so every field that varies in length is at its
/// longest.
fn production_archive(state: Vec<u8>) -> Event {
    use chrono::TimeZone;
    let mut event = Event::new(
        AgentId::new("issue-fixer").unwrap(),
        Uuid::now_v7(),
        EventPayload::InvocationArchived(InvocationArchivedPayload {
            worker_id: crate::worker::WorkerId::new(Uuid::now_v7().to_string()).unwrap(),
            final_phase: "completed".to_string(),
            final_state_blob: state,
            started_at_ms: 1_788_000_000_000,
            terminal_at_ms: 1_788_000_004_200,
        }),
    )
    .with_parent(Uuid::now_v7());
    event.envelope.timestamp = Utc.with_ymd_and_hms(2026, 11, 13, 12, 0, 0).unwrap()
        + chrono::Duration::nanoseconds(123_456_789);
    event
}

/// What a broker counts against its `max_payload` for `event`: the JSON
/// the bus publishes, and the message-id header published with it
/// (`NATS/1.0`, `Nats-Msg-Id: <event id>`, and the blank line that ends
/// the headers).
fn counted_by_the_broker(event: &Event) -> usize {
    let header = format!(
        "NATS/1.0\r\nNats-Msg-Id: {}\r\n\r\n",
        event.envelope.event_id
    );
    serde_json::to_vec(event).unwrap().len() + header.len()
}

/// An archive's size is a fixed overhead and four bytes for every three
/// bytes of state, or part of three, whatever the bytes are. The integer
/// array it replaced took two to four bytes for each byte, depending on
/// the value, so a threshold could only be estimated; this one is exact.
#[test]
fn an_archive_grows_by_four_bytes_for_every_three_of_state() {
    let overhead = counted_by_the_broker(&production_archive(Vec::new()));
    for len in [1usize, 2, 3, 4, 1000, 262_144] {
        for fill in [0u8, b'o', b'"', 0xff] {
            assert_eq!(
                counted_by_the_broker(&production_archive(vec![fill; len])),
                overhead + 4 * len.div_ceil(3),
                "{len} bytes of {fill:#04x}"
            );
        }
    }
}

/// The largest state whose archive a broker accepts, measured: an
/// archive holding that many bytes fits, and one holding a byte more
/// does not. For a stock broker (1 MiB) and for the dogfood broker
/// (16 MiB, `ops/dogfood/infra/nats.conf`); the operating guide quotes
/// both.
#[test]
fn the_largest_state_a_stock_broker_and_the_dogfood_broker_archive() {
    let overhead = counted_by_the_broker(&production_archive(Vec::new()));
    for (max_payload, largest) in [(1usize << 20, 785_949usize), (16 << 20, 12_582_429)] {
        assert_eq!(
            3 * ((max_payload - overhead) / 4),
            largest,
            "the largest state under {max_payload} bytes, from an overhead of {overhead}"
        );
        assert!(counted_by_the_broker(&production_archive(vec![b'o'; largest])) <= max_payload);
        assert!(counted_by_the_broker(&production_archive(vec![b'o'; largest + 1])) > max_payload);
    }
}

/// The cost a run's ending carries, in the form every cost on the wire
/// takes: an `f64` written as JSON's shortest round-trip decimal.
fn completed_costing(total_cost: f64) -> Event {
    Event::new(
        AgentId::new("researcher").unwrap(),
        Uuid::now_v7(),
        EventPayload::Completed(CompletedPayload {
            task_status: Default::default(),
            result_summary: None,
            total_llm_calls: 3,
            total_tool_calls: 0,
            total_cost,
            total_duration_ms: 10,
        }),
    )
}

/// **A cost reads back off the wire as it was written** (#1099): to the
/// bit, so a figure read and written again, by a republish or a reader
/// that re-serialises, is the figure the producer wrote. Three call costs
/// a run sums, left to right, to 1.5229507399999997: a fast float parser
/// reads that back as 1.5229507399999995.
#[test]
fn a_run_s_summed_cost_reads_back_off_the_wire_as_written() {
    let cost: f64 = [0.386611969, 0.434366916, 0.7019718549999999].iter().sum();
    let bytes = serde_json::to_vec(&completed_costing(cost)).unwrap();
    let EventPayload::Completed(read) = Event::from_wire(&bytes).unwrap().payload else {
        panic!("a completed reads back as one");
    };
    assert_eq!(
        read.total_cost.to_bits(),
        cost.to_bits(),
        "written {cost:?}, read back {:?}",
        read.total_cost
    );
}

/// A cost of any size a call has, spread evenly over the decades from a
/// ten-millionth of a dollar to a million: a uniform draw over the range
/// would try only costs in the thousands, never one of the size a call
/// has, nor one below 1e-5, which JSON writes with an exponent.
fn a_call_cost() -> impl proptest::strategy::Strategy<Value = f64> {
    use proptest::strategy::Strategy;
    (-7i32..6, 1.0f64..10.0).prop_map(|(decade, mantissa)| mantissa * 10f64.powi(decade))
}

/// What `cost` reads back as, off the wire.
fn read_back(cost: f64) -> f64 {
    let bytes = serde_json::to_vec(&completed_costing(cost)).unwrap();
    let EventPayload::Completed(read) = Event::from_wire(&bytes).unwrap().payload else {
        panic!("a completed reads back as one");
    };
    read.total_cost
}

proptest::proptest! {
    /// Any one call's cost reads back as written.
    #[test]
    fn any_call_cost_reads_back_off_the_wire_as_written(cost in a_call_cost()) {
        proptest::prop_assert_eq!(read_back(cost).to_bits(), cost.to_bits());
    }

    /// Any run's cost, its calls' costs summed in order as the runner
    /// sums them, reads back as written.
    #[test]
    fn any_run_s_summed_cost_reads_back_off_the_wire_as_written(
        calls in proptest::collection::vec(a_call_cost(), 1..30)
    ) {
        let cost: f64 = calls.iter().sum();
        proptest::prop_assert_eq!(read_back(cost).to_bits(), cost.to_bits());
    }
}
