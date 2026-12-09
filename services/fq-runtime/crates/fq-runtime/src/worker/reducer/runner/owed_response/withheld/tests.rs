//! What goes out in place of an `llm.response` or an `llm.failure` the
//! broker refused whole, read field by field (issues 1017 and 1202).

use serde_json::json;
use uuid::Uuid;

use super::*;
use crate::agent::AgentId;
use crate::bus::BusError;
use crate::events::{
    AssistantPart, CostMetadata, EventKind, LlmCallOrigin, LlmErrorKind, LlmFailurePayload,
    MessageToolCall, StopReason, TokenUsage, ToolCallId, annotation_keys,
};

/// The broker's answer to the whole event: refused, at this size and
/// limit.
fn refused() -> Refused {
    Refused::from_error(&BusError::PayloadTooLarge {
        event_type: EventKind::LlmResponse,
        size: 1_153_433,
        limit: 1_048_576,
    })
    .expect("a size refusal")
}

/// A sampling call's `llm.response` with everything an `llm.response` can
/// carry beside its parts: a parent, a cost, an annotation, a round and an
/// origin that are not the defaults.
fn whole() -> Event {
    let call_id = Uuid::now_v7();
    let usage = TokenUsage {
        input_tokens: 10_000,
        output_tokens: 2_000,
        cache_read_tokens: 100,
        cache_write_tokens: 20,
        cache_write_5m_tokens: Some(5),
        cache_write_1h_tokens: Some(15),
        reasoning_tokens: Some(400),
    };
    let origin = LlmCallOrigin::Sampling {
        server: "files".to_string(),
    };
    Event::new(
        AgentId::new("withheld-probe").unwrap(),
        Uuid::now_v7(),
        EventPayload::LlmResponse(LlmResponsePayload {
            round: 3,
            call_id,
            parts: vec![
                AssistantPart::Text {
                    text: "s".repeat(4096),
                },
                AssistantPart::ToolCall(MessageToolCall {
                    tool_call_id: ToolCallId::new("tc-1").unwrap(),
                    tool_name: "read".to_string(),
                    parameters: json!({"path": "x"}),
                }),
            ],
            stop_reason: StopReason::ToolUse,
            usage,
            origin: origin.clone(),
            parts_withheld: None,
        }),
    )
    .with_parent(Uuid::now_v7())
    .with_cost(CostMetadata {
        call_id,
        model: "claude-haiku".to_string(),
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        cache_read_tokens: usage.cache_read_tokens,
        cache_write_tokens: usage.cache_write_tokens,
        reasoning_tokens: usage.reasoning_tokens,
        input_cost: 0.01,
        output_cost: 0.01,
        total_cost: 0.02,
        cumulative_invocation_cost: 0.05,
        cumulative_agent_cost: 0.05,
        origin,
        reported_cost: Some(0.021),
        pricing_table: Some("litellm-main@3f9a1c0b2d4e".to_string()),
    })
    .annotate(
        annotation_keys::FLAGS,
        json!({"context_pressure": "the context is filling"}),
    )
}

/// It is the very event less its parts: the envelope whole (`event_id`,
/// timestamp, parent, cost), the annotations, round, call, stop reason,
/// usage and origin, with `parts` empty and `parts_withheld` giving the
/// refusal's two numbers. Any field it lost or changed fails here.
#[test]
fn the_event_less_its_parts_keeps_everything_else() {
    let whole = whole();
    let without_parts = StandIn::of(&whole)
        .expect("an llm.response has one")
        .saying(&refused());
    let mut expected = serde_json::to_value(&whole).unwrap();
    expected["payload"]["payload"]["parts"] = json!([]);
    expected["payload"]["payload"]["parts_withheld"] =
        json!({"size_bytes": 1_153_433, "limit_bytes": 1_048_576});
    assert_eq!(serde_json::to_value(&without_parts).unwrap(), expected);
}

/// A sampling call's billed `llm.failure` whose error message is a
/// provider's long text, with everything else an `llm.failure` can carry:
/// a parent, a cost, an annotation, a round and an origin that are not the
/// defaults.
fn whole_failure() -> Event {
    let call_id = Uuid::now_v7();
    let usage = TokenUsage {
        input_tokens: 3_000,
        output_tokens: 0,
        cache_read_tokens: 100,
        cache_write_tokens: 20,
        cache_write_5m_tokens: Some(5),
        cache_write_1h_tokens: Some(15),
        reasoning_tokens: None,
    };
    let origin = LlmCallOrigin::Elicitation {
        server: "forms".to_string(),
    };
    Event::new(
        AgentId::new("withheld-probe").unwrap(),
        Uuid::now_v7(),
        EventPayload::LlmFailure(LlmFailurePayload {
            round: 3,
            call_id,
            model: "claude-haiku".to_string(),
            error_kind: LlmErrorKind::EmptyResponse,
            error_message: "e".repeat(4096),
            duration_ms: 1_234,
            usage: Some(usage),
            origin: origin.clone(),
            error_message_withheld: None,
        }),
    )
    .with_parent(Uuid::now_v7())
    .with_cost(CostMetadata {
        call_id,
        model: "claude-haiku".to_string(),
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        cache_read_tokens: usage.cache_read_tokens,
        cache_write_tokens: usage.cache_write_tokens,
        reasoning_tokens: usage.reasoning_tokens,
        input_cost: 0.003,
        output_cost: 0.0,
        total_cost: 0.003,
        cumulative_invocation_cost: 0.05,
        cumulative_agent_cost: 0.05,
        origin,
        reported_cost: Some(0.0031),
        pricing_table: Some("litellm-main@3f9a1c0b2d4e".to_string()),
    })
    .annotate(annotation_keys::NOTES, json!("a note on the call"))
}

/// The failure's stand-in is the very event less its error message: the
/// envelope whole (`event_id`, timestamp, parent, cost), the annotations,
/// round, call, model, kind, duration, usage and origin, with
/// `error_message` empty and `error_message_withheld` giving the refusal's
/// two numbers. Any field it lost or changed fails here.
#[test]
fn the_failure_less_its_error_message_keeps_everything_else() {
    let whole = whole_failure();
    let without_message = StandIn::of(&whole)
        .expect("an llm.failure has one")
        .saying(&refused());
    let mut expected = serde_json::to_value(&whole).unwrap();
    expected["payload"]["payload"]["error_message"] = json!("");
    expected["payload"]["payload"]["error_message_withheld"] =
        json!({"size_bytes": 1_153_433, "limit_bytes": 1_048_576});
    assert_eq!(serde_json::to_value(&without_message).unwrap(), expected);
}

/// Only a call's outcome has one: any other event has nothing to withhold
/// that would keep the call's cost on the stream.
#[test]
fn only_a_calls_outcome_has_one() {
    let dispatched = Event::new(
        AgentId::new("withheld-probe").unwrap(),
        Uuid::now_v7(),
        EventPayload::LlmDispatched(crate::events::LlmDispatchedPayload {
            call_id: Uuid::now_v7(),
            model: "claude-haiku".to_string(),
        }),
    );
    assert!(StandIn::of(&dispatched).is_none());
    assert!(StandIn::of(&whole()).is_some() && StandIn::of(&whole_failure()).is_some());
}

/// What a stand-in records is the refusal the live run met, read back as
/// it was: the whole event's type, size and limit, whatever the broker's
/// limit is now. The whole event records none.
#[test]
fn a_stand_in_records_the_refusal_it_went_out_for() {
    for (whole, event_type) in [
        (whole(), EventKind::LlmResponse),
        (whole_failure(), EventKind::LlmFailure),
    ] {
        let refused = Refused::from_error(&BusError::PayloadTooLarge {
            event_type,
            size: 1_153_433,
            limit: 1_048_576,
        })
        .unwrap();
        let stand_in = StandIn::of(&whole).unwrap().saying(&refused);
        assert!(Refused::recorded_on(&whole).is_none(), "{event_type:?}");
        let recorded = Refused::recorded_on(&stand_in).expect("it records the refusal");
        assert_eq!(
            format!("{recorded:?}"),
            format!("{refused:?}"),
            "{event_type:?}"
        );
    }
}
