//! The Turn atom: one action in an invocation's conversation — the
//! opening prompt, an assistant output, a tool result, or the terminal outcome — as an
//! immutable, event-log-backed fact
//! (`docs/design/committed/operator-surface-domain-model.md`). The
//! transcript is a *rendering* composed over turns, including the
//! invocation's outcome; the dependency runs that way, never the
//! reverse.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

// The atom itself is `fq_ops::turn`, re-exported so a caller reaches
// it by the same path as before. What stays is the fold: it reads the
// event vocabulary, which is this crate's.
pub use fq_ops::turn::*;

use crate::events::{Event, EventPayload, LlmCallOrigin, LlmRequestPayload, Message};
use crate::transcript::AssistantToolCall;

/// The fold from events to turns. Stateful across a window so a tool
/// result joins its initiating call (name, parameters, and the
/// assistant turn's sequence), and so an invocation's opening prompt
/// is yielded once; the initiating events always precede the result in
/// the log, so folding forward suffices.
#[derive(Default)]
pub struct TurnFold {
    calls: HashMap<String, PendingCall>,
    /// Invocations whose opening prompt this window has already
    /// yielded. An invocation has exactly one opening prompt, but it
    /// can publish more than one opening `llm.request`: `resume`
    /// replays only *completed* WAL rows, so a crash between the
    /// request publish and the response leaves nothing to replay and
    /// the reducer re-issues the same opening call. Keyed by
    /// invocation because one fold serves many — `list_turns` walks
    /// the whole agent subject.
    prompted: HashSet<String>,
}

struct PendingCall {
    tool_name: String,
    parameters: Value,
    assistant_seq: Option<u64>,
}

/// Is this request the invocation's *opening* one — the prompt the
/// agent was launched with, rather than a later round's replay of the
/// accumulated conversation?
///
/// Decided from the event's own content, never from the fold's
/// position in the log. A fold is built fresh per read window:
/// `turn.list` walks the whole agent subject (many invocations share
/// one fold) and `turn.stream` starts at the caller's cursor, usually
/// mid-invocation. A "the first one I saw" rule would answer
/// differently per window — crowning whichever invocation the window
/// opened on, and minting a bogus prompt out of round N's replayed
/// history for anyone joining a run in progress. Two intrinsic tests,
/// each stable under any window:
///
/// * The call is an agent turn. Server-initiated sampling and
///   elicitation calls, and the evaluator completions that gate them
///   (ADR-0018), also publish `llm.request`, and their message lists
///   are system+user shaped — they are not this invocation's prompt.
/// * The message list carries no assistant and no tool message. The
///   harness's opening request is exactly system + user
///   (`reducer::harness::initial_step`); every later round re-sends
///   the whole conversation, which by then contains the preceding
///   assistant turn.
fn is_opening_request(payload: &LlmRequestPayload) -> bool {
    matches!(payload.origin, LlmCallOrigin::AgentTurn)
        && !payload
            .messages
            .iter()
            .any(|m| matches!(m, Message::Assistant { .. } | Message::ToolResults { .. }))
}

impl TurnFold {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fold one event at `seq`. Returns the turn it yields, if any —
    /// most events (dispatch middle states, lifecycle, heartbeats)
    /// yield none.
    pub fn apply(&mut self, seq: u64, event: &Event) -> Option<TurnState> {
        let envelope = &event.envelope;
        let base = |round, initiating_turn, action| TurnState {
            seq,
            invocation_id: envelope.invocation_id.to_string(),
            agent_id: envelope.agent_id.to_string(),
            round,
            timestamp_ms: envelope.timestamp.timestamp_millis(),
            initiating_turn,
            action,
        };
        match &event.payload {
            EventPayload::LlmRequest(p) if is_opening_request(p) => {
                // The prompt is not an action *within* a Round: it is
                // what the first Round answers. `round: 0` is the
                // ledger's own reading — `RoundLedger::current` is 0
                // until the first response advances it, and this event
                // is published before that (`runner::dispatch_llm`
                // publishes, then `rounds.next()` stamps the
                // response). `initiating_turn: None`: no turn caused
                // it — the trigger did, and a trigger is not a Turn.
                let prompt = crate::transcript::prompt_from_messages(
                    envelope.timestamp.timestamp_millis(),
                    &p.messages,
                )?;
                if !self.prompted.insert(envelope.invocation_id.to_string()) {
                    return None;
                }
                Some(base(
                    0,
                    None,
                    TurnAction::Prompt {
                        system: prompt.system,
                        user: prompt.user,
                    },
                ))
            }
            EventPayload::LlmResponse(p) => {
                for call in p.tool_calls() {
                    self.calls.insert(
                        call.tool_call_id.to_string(),
                        PendingCall {
                            tool_name: call.tool_name.clone(),
                            parameters: call.parameters.clone(),
                            assistant_seq: Some(seq),
                        },
                    );
                }
                let cost = envelope.cost.as_ref();
                // A response the broker refused whole went out without its
                // parts (#1017): no answer, reasoning or call is on the
                // record, only the call's cost. It folds as a failed call
                // does, the reason as its content, so it never reads as a
                // turn that said nothing.
                let withheld = p.parts_withheld.map(|withheld| withheld.to_string());
                let is_error = withheld.is_some();
                Some(base(
                    p.round,
                    None,
                    TurnAction::Assistant {
                        model: cost
                            .map(|c| c.model.clone())
                            .unwrap_or_else(|| "?".to_string()),
                        content: withheld.or_else(|| p.text()),
                        reasoning: crate::events::reduce_reasoning(&p.parts),
                        tool_calls: p
                            .tool_calls()
                            .map(|c| AssistantToolCall {
                                tool_call_id: c.tool_call_id.to_string(),
                                tool_name: c.tool_name.clone(),
                                parameters: c.parameters.clone(),
                            })
                            .collect(),
                        cost_usd: cost.map(|c| c.total_cost),
                        // Not unknown — false for a response that went out
                        // whole. An `llm.response` event exists only for a
                        // call that returned a response; a call that did
                        // not publishes `llm.failure` instead, folded below.
                        // That is the same distinction the WAL-backed
                        // transcript drew with its `is_error` column,
                        // so the bridge's byte-identity contract needs
                        // the value, not a null standing in for it.
                        is_error: Some(is_error),
                    },
                ))
            }
            // The failure fold (#447). No new `TurnAction` variant:
            // `is_error` already exists and the transcript already
            // renders `" [error]"` from it — precisely the entry the
            // WAL-backed transcript produced and the Turn-backed one
            // lost when the read path flipped. The message is the
            // content, because on a failed call it is all there is; one
            // the broker refused whole went out without it, and the
            // content says why (#1202).
            EventPayload::LlmFailure(p) => Some(base(
                p.round,
                None,
                TurnAction::Assistant {
                    model: p.model.clone(),
                    content: Some(p.error_text()),
                    // A failed call produced no turn, so there is no
                    // reasoning to show — absent, not opaque.
                    reasoning: None,
                    tool_calls: Vec::new(),
                    cost_usd: envelope.cost.as_ref().map(|c| c.total_cost),
                    is_error: Some(true),
                },
            )),
            EventPayload::ToolCall(p) => {
                // Enrich (or establish) the pending-call record; the
                // event itself is part of the assistant turn, not a
                // turn of its own.
                self.calls
                    .entry(p.tool_call_id.to_string())
                    .or_insert(PendingCall {
                        tool_name: p.tool_name.clone(),
                        parameters: p.parameters.clone(),
                        assistant_seq: None,
                    });
                None
            }
            EventPayload::ToolResult(p) => {
                let pending = self.calls.remove(&p.tool_call_id.to_string());
                let tool_name = pending
                    .as_ref()
                    .map(|c| c.tool_name.clone())
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| p.tool_name.clone());
                Some(base(
                    p.round,
                    pending.as_ref().and_then(|c| c.assistant_seq),
                    TurnAction::ToolResult {
                        tool_call_id: p.tool_call_id.to_string(),
                        tool_name,
                        parameters: pending.map(|c| c.parameters).unwrap_or(Value::Null),
                        output: Some(p.output.clone()),
                        is_error: Some(p.is_error),
                    },
                ))
            }
            // The terminal turn's `round` is a sentinel past the end,
            // not a Round anyone ran, and it is *not* the ledger's next
            // round: `RoundLedger` lives in the reducer runner, one
            // in-memory counter per driven invocation, and this fold
            // runs in the daemon's read path over the event log, where
            // no ledger exists and the terminal payload carries no
            // round of its own.
            //
            // So it is derived from what the payload does carry, and
            // the two counts do not agree: `total_llm_calls` counts
            // calls that produced an outcome (`runner/llm.rs` skips the
            // increment on a failure or an empty 200), while a failed
            // call still consumes a Round (`RoundLedger::seed_from_wal`
            // says so in as many words). On a run with retries this
            // number therefore reads *lower* than the last Assistant
            // turn's round, and nothing should sort on it — `seq` is
            // the order, here as everywhere in this atom.
            //
            // Deriving it from the fold's window instead would make the
            // answer depend on where the reader joined, which is the one
            // property this fold refuses (see `is_opening_request`).
            EventPayload::Completed(p) => Some(base(
                u64::from(p.total_llm_calls) + 1,
                None,
                TurnAction::Outcome {
                    phase: "completed".into(),
                    summary: p.result_summary.clone(),
                    is_error: false,
                },
            )),
            EventPayload::Failed(p) => Some(base(
                u64::from(p.partial_totals.total_llm_calls) + 1,
                None,
                TurnAction::Outcome {
                    phase: "failed".into(),
                    summary: Some(p.error_message.clone()),
                    is_error: true,
                },
            )),
            // The third way a run ends. `fq invocation drop` publishes
            // exactly one `invocation.operator_recovered` and **no**
            // competing terminal event — the reducer's drop path returns
            // `Suspended`, or `Unstarted` before the first WAL write, and
            // emits nothing (`reducer/runner/boundary.rs`), while the
            // coordination consumer marks the WAL row terminal, when there
            // is one, from this event alone. So the WAL-backed transcript closes a
            // dropped run and, without this arm, the Turn-backed one
            // never would: its dashboard page would tail forever.
            //
            // `phase` is carried verbatim, as the WAL row carries it:
            // the vocabulary lives in the reducer harness, not here, and
            // `mark_invocation_operator_terminal` writes the same string
            // into `invocation_state.phase` that `views::transcript`
            // then reads back into its Outcome. v1 always says "failed";
            // a future `resume` action may say "completed", which is why
            // `is_error` is derived rather than hardcoded — the same
            // "anything that is not completed failed" reading the
            // coordination consumer uses for ownership status.
            //
            // `round: 0` — a drop carries a call count only when the
            // daemon that published it knew the run's totals (issue 1169),
            // never for a run it was driving, and inventing one from the
            // fold's window would make the number depend on where the
            // reader joined. 0 is this atom's existing "no Round to claim"
            // reading (the opening prompt uses it), the same for every
            // drop, with totals or without.
            EventPayload::InvocationOperatorRecovered(p) => Some(base(
                0,
                None,
                TurnAction::Outcome {
                    phase: p.final_phase.clone(),
                    // The operator's own words, the only summary a
                    // dropped run has. Audit-only text: shown, never
                    // parsed.
                    summary: p.reason.clone(),
                    is_error: p.final_phase != "completed",
                },
            )),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentId;
    use crate::events::{
        CostMetadata, LlmResponsePayload, Message, MessageToolCall, RequestParams, StopReason,
        TokenUsage, ToolCallId, ToolResultPayload,
    };
    use crate::transcript::TranscriptEntry;
    use uuid::Uuid;

    fn user_msg(content: &str) -> Message {
        Message::user(content)
    }

    /// An `llm.request` event for one invocation, carrying `messages`
    /// verbatim — the fold's only input for the prompt turn.
    fn request_event(invocation: Uuid, origin: LlmCallOrigin, messages: Vec<Message>) -> Event {
        Event::new(
            AgentId::new("fold-probe").unwrap(),
            invocation,
            EventPayload::LlmRequest(LlmRequestPayload {
                call_id: Uuid::now_v7(),
                model: "claude-haiku".into(),
                messages,
                tools_available: Vec::new(),
                request_params: RequestParams {
                    effort: None,
                    temperature: None,
                    max_tokens: Some(4096),
                },
                origin,
            }),
        )
    }

    /// The shape the harness's `initial_step` builds: system, then the
    /// trigger's user message. Nothing else.
    fn opening_messages() -> Vec<Message> {
        vec![
            Message::system("You are a deterministic fixture."),
            user_msg("Summarise the fixture."),
        ]
    }

    /// Round 2's request: the whole conversation replayed, assistant
    /// turn and tool result included.
    fn continued_messages() -> Vec<Message> {
        let mut messages = opening_messages();
        messages.push(Message::assistant_text("Reading the file first."));
        messages.push(Message::tool_result(
            crate::events::ToolCallId::new("call_1").unwrap(),
            "deterministic",
        ));
        messages
    }

    fn assistant_event(round: u64, with_call: Option<&str>) -> Event {
        Event::new(
            AgentId::new("fold-probe").unwrap(),
            Uuid::now_v7(),
            EventPayload::LlmResponse(LlmResponsePayload {
                parts: crate::events::assistant_parts(
                    Some("thinking".into()),
                    with_call
                        .map(|id| {
                            vec![MessageToolCall {
                                tool_call_id: ToolCallId::new(id).unwrap(),
                                tool_name: "read_file".into(),
                                parameters: serde_json::json!({"path": "x"}),
                            }]
                        })
                        .unwrap_or_default(),
                ),
                round,
                call_id: Uuid::now_v7(),
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
                origin: LlmCallOrigin::default(),
                parts_withheld: None,
            }),
        )
        .with_cost(CostMetadata {
            call_id: Uuid::now_v7(),
            model: "claude-haiku".into(),
            input_tokens: 1,
            output_tokens: 1,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            input_cost: 0.0,
            output_cost: 0.0,
            total_cost: 0.01,
            cumulative_invocation_cost: 0.01,
            cumulative_agent_cost: 0.01,
            origin: Default::default(),
            reasoning_tokens: None,
            reported_cost: None,
            pricing_table: None,
        })
    }

    fn result_event(round: u64, call_id: &str, tool_name: &str) -> Event {
        Event::new(
            AgentId::new("fold-probe").unwrap(),
            Uuid::now_v7(),
            EventPayload::ToolResult(ToolResultPayload {
                round,
                tool_name: tool_name.into(),
                tool_call_id: ToolCallId::new(call_id).unwrap(),
                output: "ok".into(),
                is_error: false,
                error_kind: None,
                duration_ms: 5,
            }),
        )
    }

    /// The join: a result folded after its assistant turn carries the
    /// call's name and parameters, and names the assistant turn as
    /// its initiator in log coordinates.
    #[test]
    fn result_joins_its_initiating_turn() {
        let mut fold = TurnFold::new();
        let assistant = fold.apply(41, &assistant_event(3, Some("tc-1"))).unwrap();
        assert_eq!(assistant.round, 3);
        assert!(matches!(assistant.action, TurnAction::Assistant { .. }));

        let result = fold.apply(45, &result_event(3, "tc-1", "")).unwrap();
        assert_eq!(result.round, 3);
        assert_eq!(result.initiating_turn, Some(41));
        let TurnAction::ToolResult {
            tool_name,
            parameters,
            ..
        } = &result.action
        else {
            panic!("expected a tool-result turn");
        };
        assert_eq!(tool_name, "read_file");
        assert_eq!(parameters, &serde_json::json!({"path": "x"}));
    }

    /// A lone result (window starts after its call) renders from the
    /// event's restated tool_name, parameters null, no initiator.
    #[test]
    fn lone_result_stands_on_its_restated_name() {
        let mut fold = TurnFold::new();
        let result = fold.apply(90, &result_event(2, "tc-9", "exec")).unwrap();
        assert_eq!(result.initiating_turn, None);
        let TurnAction::ToolResult {
            tool_name,
            parameters,
            ..
        } = &result.action
        else {
            panic!("expected a tool-result turn");
        };
        assert_eq!(tool_name, "exec");
        assert_eq!(parameters, &serde_json::Value::Null);
    }

    /// The opening `llm.request` is a turn, and it is the first one:
    /// the runner publishes it before the provider call, so it sorts
    /// ahead of round 1's response on sequence alone.
    #[test]
    fn opening_request_becomes_the_first_turn() {
        let invocation = Uuid::now_v7();
        let mut fold = TurnFold::new();
        let prompt = fold
            .apply(
                10,
                &request_event(invocation, LlmCallOrigin::AgentTurn, opening_messages()),
            )
            .expect("the opening request yields a turn");
        let assistant = fold.apply(11, &assistant_event(1, None)).unwrap();

        assert!(prompt.seq < assistant.seq, "the prompt sorts first");
        // Not an action within a Round — it is what Round 1 answers.
        assert_eq!(prompt.round, 0);
        assert_eq!(prompt.initiating_turn, None);
        assert_eq!(prompt.invocation_id, invocation.to_string());
        let TurnAction::Prompt { system, user } = &prompt.action else {
            panic!("expected a prompt turn, got {:?}", prompt.action);
        };
        assert_eq!(system.as_deref(), Some("You are a deterministic fixture."));
        assert_eq!(user.as_deref(), Some("Summarise the fixture."));
    }

    /// The negative control the whole rule turns on: a later round's
    /// request re-sends the accumulated conversation, and must not
    /// produce a second prompt. Folded *alone* — no earlier request in
    /// the window — so nothing but the event's own content can be
    /// telling the fold "not the opening one". This is the case a
    /// `--follow` that joins a run in progress actually sees.
    #[test]
    fn a_later_rounds_replayed_history_is_not_a_prompt() {
        let invocation = Uuid::now_v7();
        let mut fold = TurnFold::new();
        assert!(
            fold.apply(
                77,
                &request_event(invocation, LlmCallOrigin::AgentTurn, continued_messages()),
            )
            .is_none(),
            "round N's replayed history is not the opening prompt"
        );
    }

    /// Sampling and elicitation calls (ADR-0018) publish `llm.request`
    /// too, and their message lists are system+user shaped. They are
    /// somebody else's prompt, not this invocation's.
    #[test]
    fn server_initiated_calls_mint_no_prompt() {
        let invocation = Uuid::now_v7();
        for origin in [
            LlmCallOrigin::Sampling {
                server: "docs".into(),
            },
            LlmCallOrigin::Elicitation {
                server: "docs".into(),
            },
        ] {
            let mut fold = TurnFold::new();
            assert!(
                fold.apply(
                    5,
                    &request_event(invocation, origin.clone(), opening_messages())
                )
                .is_none(),
                "{origin:?} must not mint a prompt turn"
            );
        }
    }

    /// An invocation has one opening prompt however many opening
    /// requests it published. `resume` replays only *completed* WAL
    /// rows, so a crash between the request publish and the response
    /// leaves nothing to replay and the reducer re-issues the same
    /// opening call — two identical events, one turn.
    #[test]
    fn one_prompt_per_invocation_however_many_opening_requests() {
        let invocation = Uuid::now_v7();
        let mut fold = TurnFold::new();
        assert!(
            fold.apply(
                3,
                &request_event(invocation, LlmCallOrigin::AgentTurn, opening_messages())
            )
            .is_some()
        );
        assert!(
            fold.apply(
                9,
                &request_event(invocation, LlmCallOrigin::AgentTurn, opening_messages())
            )
            .is_none(),
            "the re-issued opening call is the same prompt, not a second one"
        );
    }

    /// The dedup is per invocation, not per fold: `list_turns` walks
    /// the whole agent subject, so one fold routinely sees several
    /// invocations and each is owed its own prompt.
    #[test]
    fn one_fold_serves_every_invocations_prompt() {
        let (first, second) = (Uuid::now_v7(), Uuid::now_v7());
        let mut fold = TurnFold::new();
        assert!(
            fold.apply(
                1,
                &request_event(first, LlmCallOrigin::AgentTurn, opening_messages())
            )
            .is_some()
        );
        assert!(
            fold.apply(
                2,
                &request_event(second, LlmCallOrigin::AgentTurn, opening_messages())
            )
            .is_some(),
            "a second invocation in the same window keeps its prompt"
        );
    }

    /// The rendering bridge maps a prompt turn onto the same
    /// `TranscriptEntry::Prompt` the WAL path emits, timestamped from
    /// the request event's envelope.
    #[test]
    fn prompt_turn_bridges_to_the_prompt_entry() {
        let mut fold = TurnFold::new();
        let turn = fold
            .apply(
                4,
                &request_event(Uuid::now_v7(), LlmCallOrigin::AgentTurn, opening_messages()),
            )
            .unwrap();
        match turn.transcript_entry() {
            TranscriptEntry::Prompt {
                timestamp_ms,
                system,
                user,
            } => {
                assert_eq!(timestamp_ms, turn.timestamp_ms);
                assert_eq!(system.as_deref(), Some("You are a deterministic fixture."));
                assert_eq!(user.as_deref(), Some("Summarise the fixture."));
            }
            other => panic!("expected a prompt entry, got {other:?}"),
        }
    }

    /// #447: a failed call folds to an assistant turn flagged as an
    /// error — the `[error]` entry the WAL-backed transcript produced
    /// and the Turn-backed one lost. The fold's catch-all arm compiles
    /// happily without this, so the assertion is the only thing
    /// holding it.
    #[test]
    fn failure_folds_to_an_error_assistant_turn() {
        let failure = Event::new(
            AgentId::new("fold-probe").unwrap(),
            Uuid::now_v7(),
            EventPayload::LlmFailure(crate::events::LlmFailurePayload {
                round: 4,
                call_id: Uuid::now_v7(),
                model: "claude-haiku".into(),
                error_kind: crate::events::LlmErrorKind::RateLimited,
                error_message: "rate limited".into(),
                duration_ms: 12,
                usage: None,
                origin: Default::default(),
                error_message_withheld: None,
            }),
        );

        let turn = TurnFold::new()
            .apply(12, &failure)
            .expect("a failed call is a turn");
        assert_eq!(turn.round, 4);
        let TurnAction::Assistant {
            model,
            content,
            is_error,
            cost_usd,
            ..
        } = &turn.action
        else {
            panic!("expected an assistant turn");
        };
        assert_eq!(is_error, &Some(true));
        assert_eq!(model, "claude-haiku");
        assert_eq!(content.as_deref(), Some("rate limited"));
        assert_eq!(cost_usd, &None, "no cost metadata, no cost claim");

        // And it renders as the operator saw it before the flip.
        let rendered = crate::transcript::render_pretty(
            &[turn.transcript_entry()],
            crate::transcript::RenderOptions {
                truncate_bytes: None,
                reasoning: false,
            },
        );
        assert!(rendered.contains("[error]"), "got:\n{rendered}");
    }

    /// A response the broker refused whole went out without its parts
    /// (#1017). It folds as a failed call does: an error turn whose content
    /// says why, with the call's cost, never a turn that said nothing. The
    /// same event with its parts folds as it always did.
    #[test]
    fn a_response_without_its_parts_folds_to_an_error_turn_with_its_cost() {
        let whole = assistant_event(2, Some("tc-1"));
        let mut withheld = whole.clone();
        let EventPayload::LlmResponse(payload) = &mut withheld.payload else {
            unreachable!()
        };
        payload.parts.clear();
        payload.parts_withheld = Some(crate::events::WithheldParts {
            size_bytes: 1_153_433,
            limit_bytes: 1_048_576,
        });

        let turn = TurnFold::new()
            .apply(7, &withheld)
            .expect("a response without its parts is a turn");
        assert_eq!(turn.round, 2);
        let TurnAction::Assistant {
            model,
            content,
            reasoning,
            tool_calls,
            cost_usd,
            is_error,
        } = &turn.action
        else {
            panic!("expected an assistant turn");
        };
        assert_eq!(is_error, &Some(true));
        assert_eq!(model, "claude-haiku");
        assert_eq!(
            content.as_deref(),
            Some(
                "the model's answer is not on the record: its llm.response of 1153433 bytes \
                 exceeds the broker max_payload of 1048576 bytes"
            )
        );
        assert!(reasoning.is_none() && tool_calls.is_empty());
        assert_eq!(cost_usd, &Some(0.01), "the call's cost");
        let rendered = crate::transcript::render_pretty(
            &[turn.transcript_entry()],
            crate::transcript::RenderOptions {
                truncate_bytes: None,
                reasoning: false,
            },
        );
        assert!(rendered.contains("[error]"), "got:\n{rendered}");

        let turn = TurnFold::new().apply(7, &whole).expect("a turn");
        let TurnAction::Assistant {
            content, is_error, ..
        } = &turn.action
        else {
            panic!("expected an assistant turn");
        };
        assert_eq!(
            (content.as_deref(), is_error),
            (Some("thinking"), &Some(false)),
            "the whole response folds as it did"
        );
    }

    /// A failure the broker refused whole went out without its error
    /// message (#1202). It folds as every failed call does, an error turn
    /// with the call's cost, and its content says why the message is not
    /// there, never an empty one. Built from the wire, as a reader meets it.
    #[test]
    fn a_failure_without_its_error_message_folds_to_an_error_turn_saying_why() {
        let call_id = Uuid::now_v7();
        let whole = Event::new(
            AgentId::new("fold-probe").unwrap(),
            Uuid::now_v7(),
            EventPayload::LlmFailure(crate::events::LlmFailurePayload {
                round: 4,
                call_id,
                model: "claude-haiku".into(),
                error_kind: crate::events::LlmErrorKind::EmptyResponse,
                error_message: "e".repeat(4096),
                duration_ms: 12,
                usage: None,
                origin: Default::default(),
                error_message_withheld: None,
            }),
        )
        .with_cost(CostMetadata {
            call_id,
            model: "claude-haiku".to_string(),
            input_tokens: 1_000,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: None,
            input_cost: 0.01,
            output_cost: 0.0,
            total_cost: 0.01,
            cumulative_invocation_cost: 0.01,
            cumulative_agent_cost: 0.01,
            origin: LlmCallOrigin::default(),
            reported_cost: None,
            pricing_table: None,
        });
        let mut wire = serde_json::to_value(&whole).unwrap();
        wire["payload"]["payload"]["error_message"] = serde_json::json!("");
        wire["payload"]["payload"]["error_message_withheld"] =
            serde_json::json!({"size_bytes": 1_153_433, "limit_bytes": 1_048_576});
        let withheld = Event::from_wire(&serde_json::to_vec(&wire).unwrap()).unwrap();

        let turn = TurnFold::new()
            .apply(12, &withheld)
            .expect("a failed call is a turn");
        let TurnAction::Assistant {
            content,
            is_error,
            cost_usd,
            ..
        } = &turn.action
        else {
            panic!("expected an assistant turn");
        };
        assert_eq!(
            (content.as_deref(), is_error, cost_usd),
            (
                Some(
                    "the call's error message is not on the record: its llm.failure of \
                     1153433 bytes exceeds the broker max_payload of 1048576 bytes"
                ),
                &Some(true),
                &Some(0.01)
            ),
            "an error turn saying why, with the call's cost"
        );

        let turn = TurnFold::new().apply(12, &whole).expect("a turn");
        let TurnAction::Assistant { content, .. } = &turn.action else {
            panic!("expected an assistant turn");
        };
        assert_eq!(
            content.as_deref(),
            Some("e".repeat(4096).as_str()),
            "the whole failure folds as it did"
        );
    }

    #[test]
    fn terminal_events_become_final_outcome_turns() {
        let completed = Event::new(
            AgentId::new("fold-probe").unwrap(),
            Uuid::now_v7(),
            EventPayload::Completed(crate::events::CompletedPayload {
                task_status: crate::events::TaskStatus::Success,
                result_summary: Some("shipped it".into()),
                total_llm_calls: 3,
                total_tool_calls: 1,
                total_cost: 0.2,
                total_duration_ms: 50,
            }),
        );
        let completed_turn = TurnFold::new().apply(20, &completed).unwrap();
        assert_eq!(completed_turn.seq, 20);
        assert_eq!(completed_turn.round, 4);
        assert_eq!(completed_turn.initiating_turn, None);
        assert!(matches!(
            &completed_turn.action,
            TurnAction::Outcome { phase, summary, is_error: false }
                if phase == "completed" && summary.as_deref() == Some("shipped it")
        ));

        let failed = Event::new(
            AgentId::new("fold-probe").unwrap(),
            Uuid::now_v7(),
            EventPayload::Failed(crate::events::FailedPayload {
                error_kind: crate::events::FailureKind::RuntimeError,
                error_message: "runner stopped".into(),
                phase: crate::events::FailurePhase::Reducer,
                partial_totals: crate::events::InvocationTotals {
                    total_llm_calls: 2,
                    ..Default::default()
                },
                detail: None,
            }),
        );
        let failed_turn = TurnFold::new().apply(21, &failed).unwrap();
        assert_eq!(failed_turn.round, 3);
        assert_eq!(failed_turn.initiating_turn, None);
        assert!(matches!(
            &failed_turn.action,
            TurnAction::Outcome { phase, summary, is_error: true }
                if phase == "failed" && summary.as_deref() == Some("runner stopped")
        ));
    }

    /// An operator drop is the third terminal event, and the only one
    /// that arrives alone: `fq invocation drop` publishes
    /// `invocation.operator_recovered` and nothing else — no `Failed`
    /// follows it. The WAL transcript closes such a run from the row the
    /// coordination consumer marks terminal, so the Turn-backed one must
    /// close it too, or a dropped run's page tails forever.
    #[test]
    fn an_operator_drop_is_a_terminal_outcome_turn() {
        let dropped = |final_phase: &str, reason: Option<&str>| {
            Event::new(
                AgentId::new("fold-probe").unwrap(),
                Uuid::now_v7(),
                EventPayload::InvocationOperatorRecovered(
                    crate::events::InvocationOperatorRecoveredPayload {
                        action: "drop".into(),
                        final_phase: final_phase.into(),
                        reason: reason.map(str::to_string),
                        requested_by: None,
                        archive: None,
                        totals: None,
                    },
                ),
            )
        };

        let turn = TurnFold::new()
            .apply(31, &dropped("failed", Some("stuck on a dead broker")))
            .expect("a drop ends the invocation");
        assert_eq!(turn.seq, 31);
        assert_eq!(turn.round, 0);
        assert_eq!(turn.initiating_turn, None);
        assert!(
            matches!(
                &turn.action,
                TurnAction::Outcome { phase, summary, is_error: true }
                    if phase == "failed" && summary.as_deref() == Some("stuck on a dead broker")
            ),
            "got {:?}",
            turn.action
        );
        // The phase the WAL row would carry, rendered the same way.
        assert!(matches!(
            turn.transcript_entry(),
            TranscriptEntry::Outcome { phase, .. } if phase == "failed"
        ));

        // A drop with no reason has no summary to show — absent, not
        // an empty string.
        let bare = TurnFold::new().apply(32, &dropped("failed", None)).unwrap();
        assert!(matches!(
            &bare.action,
            TurnAction::Outcome { summary: None, .. }
        ));

        // `is_error` is derived from the phase, not hardcoded: the
        // payload's vocabulary is the harness's and a future `resume`
        // action may close a run as completed.
        let recovered = TurnFold::new()
            .apply(33, &dropped("completed", None))
            .unwrap();
        assert!(matches!(
            &recovered.action,
            TurnAction::Outcome { phase, is_error: false, .. } if phase == "completed"
        ));
    }

    #[test]
    fn no_terminal_event_means_no_outcome_turn() {
        let turn = TurnFold::new().apply(7, &assistant_event(1, None)).unwrap();
        assert!(!matches!(turn.action, TurnAction::Outcome { .. }));
    }

    /// The rendering bridge maps turns onto the exact transcript
    /// entries the WAL path produces — the flip's byte contract.
    #[test]
    fn transcript_entry_bridge_matches_shapes() {
        let mut fold = TurnFold::new();
        let turn = fold.apply(7, &assistant_event(1, None)).unwrap();
        match turn.transcript_entry() {
            TranscriptEntry::Assistant {
                model,
                cost_usd,
                is_error,
                ..
            } => {
                assert_eq!(model, "claude-haiku");
                assert_eq!(cost_usd, Some(0.01));
                // The WAL path renders a completed call as
                // `is_error: false`; a response event means exactly
                // that, so the bridge must not weaken it to `null`.
                assert_eq!(is_error, Some(false));
            }
            other => panic!("expected an assistant entry, got {other:?}"),
        }

        let outcome_event = Event::new(
            AgentId::new("fold-probe").unwrap(),
            Uuid::now_v7(),
            EventPayload::Completed(crate::events::CompletedPayload {
                task_status: crate::events::TaskStatus::Success,
                result_summary: Some("done".into()),
                total_llm_calls: 1,
                total_tool_calls: 0,
                total_cost: 0.01,
                total_duration_ms: 10,
            }),
        );
        // Built independently of the folded turn: the timestamp comes
        // from the *event*, which is what the fold is claimed to carry
        // through, not from the turn the fold produced. Compared against
        // the folded turn's own `timestamp_ms` this assertion could only
        // ever fail on `phase`.
        let event_ms = outcome_event.envelope.timestamp.timestamp_millis();
        let outcome = TurnFold::new().apply(8, &outcome_event).unwrap();
        assert_eq!(
            serde_json::to_vec(&outcome.transcript_entry()).unwrap(),
            serde_json::to_vec(&TranscriptEntry::Outcome {
                timestamp_ms: event_ms,
                phase: "completed".into(),
            })
            .unwrap(),
            "the bridge carries the terminal event's own timestamp and phase"
        );
    }

    /// The equivalence that matters, stated against the **real** WAL
    /// producer rather than a literal rebuilt from the fold's own
    /// output: one run, closed once, read both ways.
    ///
    /// `Views::transcript` synthesises its Outcome from the invocation
    /// row's `terminal_at` (`views/transcript.rs`), stamped by the
    /// runner before the state upsert; the fold takes the terminal
    /// event's envelope timestamp, stamped when `Event::new` builds it
    /// afterwards. So the honest contract is: every field equal but the
    /// timestamp, and the two timestamps near — the same terminal
    /// instant read twice off one clock, never the same number. Both
    /// readings here come from that one clock, moments apart, exactly
    /// as production takes them.
    #[tokio::test]
    async fn folded_outcome_matches_the_wal_outcome() {
        use crate::control_plane::projection::ProjectionStore;
        use crate::control_plane::store::ControlPlaneStore;
        use crate::db::RuntimeDbPaths;
        use crate::views::Views;
        use crate::worker::store::{InvocationStateRow, WorkerStore};

        /// The gap the two clock reads can open in a test process. Wide
        /// enough that a loaded CI box cannot flake it, narrow enough
        /// that a timestamp taken from somewhere other than this run's
        /// terminal instant fails.
        const NEAR_MS: i64 = 60_000;

        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimeDbPaths::under(dir.path());
        let invocation = Uuid::now_v7();
        let inv = invocation.to_string();

        // The WAL side: one completed dispatch so the transcript exists
        // at all, and the terminal row the Outcome is synthesised from.
        let terminal_at = chrono::Utc::now().timestamp_millis();
        {
            let ws = WorkerStore::open(&paths.worker).await.unwrap();
            ws.write_llm_intent(
                &inv,
                "req-1",
                "claude-haiku",
                "{}",
                &crate::events::LlmCallOrigin::AgentTurn,
                terminal_at - 3,
            )
            .await
            .unwrap();
            ws.write_llm_dispatched(&inv, "req-1", terminal_at - 2)
                .await
                .unwrap();
            ws.write_llm_completed(
                &inv,
                "req-1",
                r#"{"content":"done"}"#,
                false,
                0.01,
                terminal_at - 1,
            )
            .await
            .unwrap();
            ws.upsert_invocation_state(&InvocationStateRow {
                invocation_id: inv.clone(),
                agent_id: "fold-probe".into(),
                schema_version: 1,
                phase: "completed".into(),
                state_blob: vec![],
                step_index: 1,
                started_at: terminal_at - 10,
                updated_at: terminal_at,
                terminal_at: Some(terminal_at),
                workspace_ref: None,
                archive_status: None,
                archive_published_at: None,
                trigger_source: None,
                trigger_subject: None,
                trigger_payload: None,
                terminal_outcome: None,
                terminal_published_at: None,
            })
            .await
            .unwrap();
            let _cp = ControlPlaneStore::open(&paths.control_plane).await.unwrap();
            let _proj = ProjectionStore::open(&paths.projection).await.unwrap();
        }

        // The turn side: the terminal event the same run publishes,
        // stamped by `Event::new` from the same clock a moment later.
        let folded = TurnFold::new()
            .apply(
                8,
                &Event::new(
                    AgentId::new("fold-probe").unwrap(),
                    invocation,
                    EventPayload::Completed(crate::events::CompletedPayload {
                        task_status: crate::events::TaskStatus::Success,
                        result_summary: Some("done".into()),
                        total_llm_calls: 1,
                        total_tool_calls: 0,
                        total_cost: 0.01,
                        total_duration_ms: 10,
                    }),
                ),
            )
            .expect("a terminal event is a turn")
            .transcript_entry();

        let views = Views::open(&paths).await.unwrap();
        let wal = views
            .transcript(&inv)
            .await
            .unwrap()
            .expect("the run has dispatch rows")
            .pop()
            .expect("the WAL transcript closes with its outcome");
        assert!(
            matches!(wal, TranscriptEntry::Outcome { .. }),
            "the WAL transcript must close with an Outcome, got {wal:?}"
        );

        // Compared as JSON so a field added to `TranscriptEntry::Outcome`
        // later is covered without touching this test.
        let mut wal_json = serde_json::to_value(&wal).unwrap();
        let mut folded_json = serde_json::to_value(&folded).unwrap();
        let wal_ms = wal_json
            .as_object_mut()
            .unwrap()
            .remove("timestamp_ms")
            .and_then(|v| v.as_i64())
            .expect("wal timestamp");
        let folded_ms = folded_json
            .as_object_mut()
            .unwrap()
            .remove("timestamp_ms")
            .and_then(|v| v.as_i64())
            .expect("folded timestamp");

        assert_eq!(
            wal_json, folded_json,
            "every Outcome field but the timestamp must agree with the WAL producer"
        );
        assert!(
            (wal_ms - folded_ms).abs() <= NEAR_MS,
            "the two producers read one terminal instant: WAL {wal_ms} vs folded {folded_ms}"
        );
    }
}
