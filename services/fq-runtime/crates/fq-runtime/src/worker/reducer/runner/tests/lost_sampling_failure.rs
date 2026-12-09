//! A billed sampling call that fails, and whose `llm.failure` publish is
//! lost (issue 1167).
//!
//! An MCP server can ask the run's model for a completion while one of its
//! tools runs (sampling), or for input (elicitation). A model call made for
//! one is billed like any other, and when it fails its `llm.failure` is the
//! only event that carries its usage and cost. The failure does not end the
//! run: the server's request is declined, and the agent goes on (ADR-0018).
//!
//! The call is made while the tool that asked for it runs, with the tool's
//! row `dispatched`. So a bus fault or a stop at the call's publishes leaves
//! that tool call ambiguous: a resume refuses the run, and it waits for an
//! operator. An operator's `fq invocation resume` records the tool's
//! interrupted result and resumes the run. That resume has to put the
//! call's `llm.failure` on the stream, once, before the run goes on, or the
//! call's spend is missing from every cost report.
//!
//! The run here makes three billed calls: a turn that asks for the tool,
//! the sampling call the tool's server asks for, which comes back empty and
//! is billed for its prompt, and a closing turn. It uses the harness of the
//! lost failure (`lost_failure.rs`). The recording sink keeps every copy it
//! is given, as the stream does once the broker's duplicate window has
//! passed, so a copy published twice is checked where the window no longer
//! helps: in the projection the cost reports read.

use super::lost_failure::{TOOL, World, a_world, assert_same_event, cost_of, usage};
use super::*;
use crate::control_plane::projection::store::ProjectionStore;
use crate::events::LlmCallOrigin;
use crate::test_support::oracle::check_resume_trace;
use crate::test_support::sim::SIM_SAMPLING_SERVER;
use crate::worker::ResumeError;

/// What each agent turn is billed for, tokens in and out: the turn that
/// asks for the tool, and the closing one.
const TURNS: [(u32, u32); 2] = [(10_000, 2_000), (1_000, 100)];

/// The sampling call comes back empty and is billed for its prompt.
const SAMPLED_PROMPT: u32 = 3_000;

/// The publishes of the run: `triggered`, the first turn's `llm.request`,
/// `llm.dispatched` and `llm.response`, the tool's `tool.call` and
/// `tool.dispatched`, the sampling call's `llm.request` (6),
/// `llm.dispatched` (7) and `llm.failure` (8), the tool's `tool.result`
/// (9), the closing turn's three, `completed` and `invocation.archived`.
const AT_DISPATCHED: usize = 7;
const AT_FAILURE: usize = 8;
const AT_TOOL_RESULT: usize = 9;

/// What the sampling call was billed.
fn sampling_cost() -> f64 {
    cost_of(usage(SAMPLED_PROMPT, 0))
}

/// What the run was billed: its three calls, summed in the order the run
/// summed them.
fn billed() -> f64 {
    cost_of(usage(TURNS[0].0, TURNS[0].1))
        + sampling_cost()
        + cost_of(usage(TURNS[1].0, TURNS[1].1))
}

/// The model's answers, in the order the run asks for them: the turn that
/// asks for the tool, the sampling call's empty answer, the closing turn.
fn answers() -> Vec<ChatResponse> {
    vec![
        tool_use(TOOL, "tc-0", json!({}), TURNS[0]),
        ChatResponse {
            parts: vec![],
            stop_reason: StopReason::EndTurn,
            usage: usage(SAMPLED_PROMPT, 0),
            reported_cost_usd: None,
        },
        canned("done", TURNS[1].0, TURNS[1].1),
    ]
}

/// A model that gives `answers`, in order.
fn model(answers: &[ChatResponse]) -> FixtureClient {
    let llm = FixtureClient::new();
    for answer in answers {
        llm.push_response(answer.clone());
    }
    llm
}

/// The harness of the lost failure, with an agent granted sampling from
/// the tool's server, and a tool whose first call samples once.
async fn a_sampling_world() -> World {
    let mut world = a_world().await;
    world.agent = Agent::builder()
        .id(unique_agent_id("lost-sampling"))
        .model("claude-haiku")
        .system_prompt("be brief")
        .tools([TOOL])
        .budget(1.0)
        .sampling_grant(crate::agent::SamplingGrant {
            servers: vec![SIM_SAMPLING_SERVER.to_string()],
            max_cost: None,
        })
        .build()
        .unwrap();
    world.tool.sample_on(&[0]);
    world
}

/// Run until the publish numbered `index`, which fails and must be the
/// publish of `kind`. Returns the model, which says what the run asked.
async fn stopped_at(world: &World, index: usize, kind: &str) -> FixtureClient {
    let llm = model(&answers());
    world.sink.fail_publish_at(index);
    let outcome = run(world, &llm).await;
    assert!(
        matches!(outcome, Err(ExecutorError::Bus(_))),
        "the stop: {outcome:?}"
    );
    let refused = world.sink.refused();
    let [lost] = &refused[..] else {
        panic!("one publish refused: {refused:?}");
    };
    assert_eq!(
        lost.payload.event_type(),
        kind,
        "the publish the stop falls at"
    );
    llm
}

/// The run, its tool's server sampling through the runner.
async fn run(world: &World, llm: &FixtureClient) -> Result<InvocationOutcome, ExecutorError> {
    world
        .runner
        .run_with_server_requests(
            &world.agent,
            llm,
            TriggerSource::Manual,
            None,
            json!("go"),
            Some(world.tool.sampling_channel()),
        )
        .await
}

/// The next start finds the tool call ambiguous: a resume refuses the run,
/// and it waits for an operator. `fq invocation resume` records the tool's
/// interrupted result, then resumes the run.
async fn the_operators_resume(
    world: &World,
    asked: &FixtureClient,
) -> Result<InvocationOutcome, ExecutorError> {
    world.sink.clear_fault();
    let refused = world
        .runner
        .resume(&world.agent, &FixtureClient::new(), world.invocation_id())
        .await;
    assert!(
        matches!(
            refused,
            Err(ExecutorError::Resume(ResumeError::AmbiguousWal { .. }))
        ),
        "the tool call is ambiguous, and the run waits for an operator: {refused:?}"
    );
    let injected = world
        .store
        .inject_interrupted_results(&world.invocation_id().to_string())
        .await
        .unwrap();
    assert_eq!(injected, ["tc-0"], "the tool's interrupted result");
    resumed(world, asked).await
}

/// The run resumed, with a model that gives the answers the stopped run
/// had not asked for.
async fn resumed(world: &World, asked: &FixtureClient) -> Result<InvocationOutcome, ExecutorError> {
    world.sink.clear_fault();
    let in_flight = world.store.find_in_flight_invocations().await.unwrap();
    assert_eq!(in_flight.len(), 1, "the stop left the run in flight");
    let rest = model(&answers()[asked.requests().len()..]);
    world
        .runner
        .resume(&world.agent, &rest, world.invocation_id())
        .await
}

/// Every copy on the stream of the sampling call's `llm.failure`: each is
/// the one event, with the call's usage and cost. Fails when there is none.
fn copies_of_the_sampling_failure(events: &[Event]) -> Vec<Event> {
    let copies: Vec<Event> = events
        .iter()
        .filter(|event| matches!(event.payload, EventPayload::LlmFailure(_)))
        .cloned()
        .collect();
    let Some(first) = copies.first() else {
        panic!(
            "the sampling call's llm.failure, with its usage and cost, is on the stream: {:?}",
            events
                .iter()
                .map(|event| event.payload.event_type())
                .collect::<Vec<_>>()
        );
    };
    for copy in &copies[1..] {
        assert_same_event(copy, first, "every copy on the stream is the one event");
    }
    let EventPayload::LlmFailure(payload) = &first.payload else {
        unreachable!()
    };
    assert_eq!(
        payload.origin,
        LlmCallOrigin::Sampling {
            server: SIM_SAMPLING_SERVER.to_string()
        },
        "the sampling call's"
    );
    assert_eq!(
        payload.usage.map(|usage| usage.input_tokens),
        Some(SAMPLED_PROMPT),
        "the call's usage"
    );
    let cost = first.envelope.cost.as_ref().expect("the call is priced");
    assert!(
        (cost.total_cost - sampling_cost()).abs() < 1e-12,
        "the call's cost: {cost:?}"
    );
    copies
}

/// What the stopped and resumed run left, checked: it completed, its
/// `completed` carries the run's cost, the sampling call's among it, the
/// projection folded from every event on the stream, copies included,
/// gives the run the cost it was billed, once, the resume's own publishes
/// are a resume trace, and nothing is left in flight.
async fn assert_the_run_ended_with_its_cost_counted_once(
    world: &World,
    resumed: &Result<InvocationOutcome, ExecutorError>,
    from: usize,
) {
    assert!(
        matches!(resumed, Ok(InvocationOutcome::Completed { .. })),
        "the resume completes the run: {resumed:?}"
    );
    let events = world.sink.events();
    let invocation_id = world.invocation_id().to_string();

    let completed: Vec<&Event> = events
        .iter()
        .filter(|event| matches!(event.payload, EventPayload::Completed(_)))
        .collect();
    let [completed] = &completed[..] else {
        panic!("one completed: {completed:?}");
    };
    let EventPayload::Completed(payload) = &completed.payload else {
        unreachable!()
    };
    assert!(
        (payload.total_cost - billed()).abs() < 1e-12,
        "the run's cost, {}, is on its completed: {}",
        billed(),
        payload.total_cost
    );
    assert_eq!(
        (payload.total_llm_calls, payload.total_tool_calls),
        (2, 1),
        "the run's call counts: agent turns only, and the tool call"
    );

    let projection = ProjectionStore::open(&world.dir.path().join("projection.db"))
        .await
        .unwrap();
    for (seq, event) in events.iter().enumerate() {
        projection
            .insert_event(event, Some(seq as u64))
            .await
            .unwrap();
    }
    let run = projection
        .cost_of_invocation(&invocation_id)
        .await
        .unwrap()
        .expect("the run's cost is on record");
    assert!(
        (run.total_cost - billed()).abs() < 1e-12,
        "the run's cost in the projection is {}, billed {}",
        run.total_cost,
        billed()
    );
    assert_eq!(
        (run.event_count, run.total_input_tokens),
        (3, i64::from(TURNS[0].0 + SAMPLED_PROMPT + TURNS[1].0)),
        "one row for each call"
    );
    let agents = projection
        .cost_summary(Some(world.agent.id().as_str()), None)
        .await
        .unwrap();
    let [agent] = &agents[..] else {
        panic!("one agent: {agents:?}");
    };
    assert!(
        (agent.total_cost - billed()).abs() < 1e-12,
        "fq costs reads {} for the agent, billed {}",
        agent.total_cost,
        billed()
    );

    if let Err(violations) = check_resume_trace(&events[from..]) {
        let lines: Vec<String> = violations.iter().map(|v| format!("  - {v}")).collect();
        panic!("the resume's trace:\n{}", lines.join("\n"));
    }
    assert!(
        world
            .store
            .find_in_flight_invocations()
            .await
            .unwrap()
            .is_empty(),
        "nothing for the next start to resume"
    );
}

/// **Red before issue 1167.** A bus fault at the sampling call's
/// `llm.failure`, after the call was billed and its row closed. The fault
/// ends the run's drive, with the tool call it ran in ambiguous and the
/// call's cost on no event. The operator's resume publishes that very
/// event, chained to the call's `llm.dispatched`, before the run goes on,
/// and the run's next events chain on from it.
#[tokio::test]
async fn a_lost_sampling_failure_reaches_the_stream_on_the_operators_resume() {
    let world = a_sampling_world().await;
    let asked = stopped_at(&world, AT_FAILURE, "llm_failure").await;
    let from = world.sink.events().len();
    let resumed = the_operators_resume(&world, &asked).await;
    let events = world.sink.events();
    let copies = copies_of_the_sampling_failure(&events);
    let [failure] = &copies[..] else {
        panic!("the sampling call's llm.failure, one copy: {copies:?}");
    };
    assert_same_event(
        failure,
        &world.sink.refused()[0],
        "the resume publishes the llm.failure the fault lost, itself",
    );
    let dispatched = &events[AT_DISPATCHED];
    assert!(
        matches!(&dispatched.payload, EventPayload::LlmDispatched(_)),
        "the sampling call's llm.dispatched went out: {dispatched:?}"
    );
    assert_eq!(
        failure.envelope.parent_event_id,
        Some(dispatched.envelope.event_id),
        "chained to the sampling call's llm.dispatched"
    );
    assert_eq!(
        events[from].envelope.event_id, failure.envelope.event_id,
        "the resume opens on it"
    );
    assert_eq!(
        events[from + 1].envelope.parent_event_id,
        Some(failure.envelope.event_id),
        "the resumed run's events chain on from it"
    );
    assert_the_run_ended_with_its_cost_counted_once(&world, &resumed, from).await;
}

/// **Red before issue 1167.** The stop falls at the sampling call's
/// `llm.dispatched`: neither of the call's events went out. The operator's
/// resume publishes the call's `llm.failure`, from the copy its row keeps.
#[tokio::test]
async fn a_stop_at_the_sampling_calls_dispatched_keeps_its_cost_on_the_stream() {
    let world = a_sampling_world().await;
    let asked = stopped_at(&world, AT_DISPATCHED, "llm_dispatched").await;
    let from = world.sink.events().len();
    let resumed = the_operators_resume(&world, &asked).await;
    let events = world.sink.events();
    let copies = copies_of_the_sampling_failure(&events);
    assert_eq!(copies.len(), 1, "one copy");
    assert_eq!(
        events[from].envelope.event_id, copies[0].envelope.event_id,
        "the resume opens on it"
    );
    assert_the_run_ended_with_its_cost_counted_once(&world, &resumed, from).await;
}

/// **Red before issue 1167.** The sampling call's `llm.failure` reached the
/// stream, and the run never learned it: the broker stored it and the
/// acknowledgement was lost, or the daemon stopped before it acted on it.
/// The resume cannot tell this from a publish that was lost, and publishes
/// it again: the same event, with the same `event_id`, which a broker inside
/// its duplicate window drops and which the projection, an upsert on
/// `event_id`, counts once past it. The cost reports count the call once.
#[tokio::test]
async fn a_sampling_failure_out_before_the_stop_is_counted_once() {
    let world = a_sampling_world().await;
    let asked = model(&answers());
    world.sink.lose_ack_at(AT_FAILURE);
    let outcome = run(&world, &asked).await;
    assert!(
        matches!(outcome, Err(ExecutorError::Bus(_))),
        "the stop: {outcome:?}"
    );
    assert_eq!(
        world
            .sink
            .events()
            .last()
            .map(|event| event.payload.event_type()),
        Some("llm_failure"),
        "the sampling call's llm.failure is out, and nothing after it"
    );
    let from = world.sink.events().len();
    let resumed = the_operators_resume(&world, &asked).await;
    let events = world.sink.events();
    assert_eq!(
        copies_of_the_sampling_failure(&events).len(),
        2,
        "the resume's copy is the second on the stream, so the projection below meets both"
    );
    assert!(
        matches!(events[from].payload, EventPayload::LlmFailure(_)),
        "the resume opens on it"
    );
    assert_the_run_ended_with_its_cost_counted_once(&world, &resumed, from).await;
}

/// **Red before issue 1167.** The resume that publishes a lost sampling
/// `llm.failure` lets the row's copy go once it is out: when that resume
/// stops too, at its next publish, the one after it publishes the failure
/// no more.
#[tokio::test]
async fn a_sampling_failure_published_again_is_not_published_by_the_next_resume() {
    let world = a_sampling_world().await;
    let asked = stopped_at(&world, AT_FAILURE, "llm_failure").await;
    world.sink.clear_fault();
    // The resume's publishes: the kept llm.failure, the notice that the run
    // was resumed, then the closing turn's llm.request, which this second
    // stop falls at.
    world.sink.fail_publish_at(world.sink.events().len() + 2);
    let injected = world
        .store
        .inject_interrupted_results(&world.invocation_id().to_string())
        .await
        .unwrap();
    assert_eq!(injected, ["tc-0"], "the tool's interrupted result");
    let rest = model(&answers()[asked.requests().len()..]);
    let stopped_again = world
        .runner
        .resume(&world.agent, &rest, world.invocation_id())
        .await;
    assert!(
        matches!(stopped_again, Err(ExecutorError::Bus(_))),
        "the second stop: {stopped_again:?}"
    );
    assert_eq!(
        copies_of_the_sampling_failure(&world.sink.events()).len(),
        1,
        "the stopped resume published the kept llm.failure before its stop"
    );
    assert_eq!(
        world
            .sink
            .refused()
            .last()
            .map(|event| event.payload.event_type()),
        Some("llm_request"),
        "the second stop falls at the resumed run's own call"
    );
    let from = world.sink.events().len();
    let resumed = resumed(&world, &asked).await;
    let events = world.sink.events();
    assert_eq!(copies_of_the_sampling_failure(&events).len(), 1, "one copy");
    assert_the_run_ended_with_its_cost_counted_once(&world, &resumed, from).await;
}

/// The run stopped after the sampling call's `llm.failure` went out and the
/// tool call it ran in finished, at the tool's `tool.result`. Nothing is
/// ambiguous, and the resume needs no operator. It publishes no
/// `llm.failure` again: the call's is on the stream once.
#[tokio::test]
async fn a_resume_publishes_no_sampling_failure_that_went_out() {
    let world = a_sampling_world().await;
    let asked = stopped_at(&world, AT_TOOL_RESULT, "tool_result").await;
    let from = world.sink.events().len();
    let resumed = resumed(&world, &asked).await;
    let events = world.sink.events();
    assert_eq!(copies_of_the_sampling_failure(&events).len(), 1, "one copy");
    assert!(
        !events[from..]
            .iter()
            .any(|event| matches!(event.payload, EventPayload::LlmFailure(_))),
        "the resume publishes no llm.failure: {:?}",
        events[from..]
            .iter()
            .map(|event| event.payload.event_type())
            .collect::<Vec<_>>()
    );
    assert_the_run_ended_with_its_cost_counted_once(&world, &resumed, from).await;
}

/// Which failed call's row lets its `llm.failure` go once it is out, and
/// which a resume finds owed when the publish was lost. A sampling or
/// elicitation call's does both: its run goes on. An agent turn's does
/// neither: its row keeps the event for good, for the reproduction of the
/// run's ending, which publishes it (issue 1108), and that is not this.
#[tokio::test]
async fn only_a_server_requests_failure_is_let_go_once_out_and_owed_when_lost() {
    let server_requests = [
        LlmCallOrigin::Sampling {
            server: SIM_SAMPLING_SERVER.to_string(),
        },
        LlmCallOrigin::Elicitation {
            server: SIM_SAMPLING_SERVER.to_string(),
        },
    ];
    for origin in [LlmCallOrigin::AgentTurn].iter().chain(&server_requests) {
        // The call's publishes: llm.request, llm.dispatched, llm.failure (2).
        for lost in [false, true] {
            let world = a_world().await;
            let llm = model(&answers()[1..2]);
            if lost {
                world.sink.fail_publish_at(2);
            }
            let invocation_id = Uuid::now_v7();
            let mut totals = InvocationTotals::default();
            let mut cursor = None;
            let request = ModelRequest {
                model: "claude-haiku".to_string(),
                messages: vec![Message::User {
                    text: "sample me".to_string(),
                }],
                tools: Vec::new(),
                params: RequestParams {
                    effort: None,
                    temperature: None,
                    max_tokens: None,
                },
            };
            let dispatched = world
                .runner
                .dispatch_llm(
                    &mut InvocationCtx::new(
                        &llm,
                        world.agent.id(),
                        invocation_id,
                        &mut totals,
                        &mut cursor,
                    ),
                    request,
                    origin.clone(),
                    None,
                )
                .await;
            let case = format!("{origin:?}, the publish lost: {lost}");
            match &dispatched {
                Err(ExecutorError::Bus(_)) => assert!(lost, "{case}"),
                Ok(Err(_)) => assert!(!lost, "{case}"),
                _ => panic!("{case}: the call fails, or its publish does"),
            }
            let inv = invocation_id.to_string();
            let rows = world
                .store
                .list_llm_dispatches_for_invocation(&inv)
                .await
                .unwrap();
            let [row] = &rows[..] else {
                panic!("{case}: one row: {rows:?}");
            };
            let kept = world
                .store
                .llm_failure_event(&inv, &row.request_id)
                .await
                .unwrap();
            let owed = world.store.unpublished_llm_failures(&inv).await.unwrap();
            let server_request = *origin != LlmCallOrigin::AgentTurn;
            assert_eq!(
                kept.is_some(),
                lost || !server_request,
                "{case}: the row keeps its llm.failure"
            );
            assert_eq!(
                owed.iter()
                    .map(|(request_id, _)| request_id.as_str())
                    .collect::<Vec<_>>(),
                if lost && server_request {
                    vec![row.request_id.as_str()]
                } else {
                    vec![]
                },
                "{case}: what a resume finds owed"
            );
        }
    }
}

/// The operator drops the run instead of resuming it, the other way out of
/// the ambiguous tool call (issue 1169). The drop publishes the sampling
/// call's kept `llm.failure` before it goes out, through `publish_owed`, as
/// the resume does: the very event, once. The row lets it go, so a second
/// drop publishes it no more, and the projection counts the call once. The
/// drop's totals carry the call's cost among the run's.
#[tokio::test]
async fn an_operators_drop_publishes_a_lost_sampling_failure_once() {
    let world = a_sampling_world().await;
    stopped_at(&world, AT_FAILURE, "llm_failure").await;
    world.sink.clear_fault();
    let invocation_id = world.invocation_id();

    let first = world
        .runner
        .before_drop(invocation_id)
        .await
        .expect("what the rows keep goes out");
    let second = world
        .runner
        .before_drop(invocation_id)
        .await
        .expect("a second drop goes ahead");

    let events = world.sink.events();
    let copies = copies_of_the_sampling_failure(&events);
    let [failure] = &copies[..] else {
        panic!("the sampling call's llm.failure, one copy: {copies:?}");
    };
    assert_same_event(
        failure,
        &world.sink.refused()[0],
        "the drop publishes the llm.failure the fault lost, itself",
    );
    let spent = cost_of(usage(TURNS[0].0, TURNS[0].1)) + sampling_cost();
    for totals in [first, second] {
        let totals = totals.expect("the drop carries the run's totals");
        assert_eq!(
            (totals.total_llm_calls, totals.total_tool_calls),
            (1, 0),
            "one agent turn answered; the tool call is ambiguous"
        );
        assert!(
            (totals.total_cost - spent).abs() < 1e-12,
            "the run's cost, the sampling call's among it: {totals:?}"
        );
    }
    let projection = ProjectionStore::open(&world.dir.path().join("projection.db"))
        .await
        .unwrap();
    for (seq, event) in events.iter().enumerate() {
        projection
            .insert_event(event, Some(seq as u64))
            .await
            .unwrap();
    }
    let run = projection
        .cost_of_invocation(&invocation_id.to_string())
        .await
        .unwrap()
        .expect("the run's cost is on record");
    assert!(
        (run.total_cost - spent).abs() < 1e-12 && run.event_count == 2,
        "the projection counts each call once: {run:?}"
    );
}
