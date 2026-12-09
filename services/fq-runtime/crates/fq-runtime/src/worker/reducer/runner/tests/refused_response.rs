//! A model's answer too large for the broker (issue 1017).
//!
//! A successful call's `llm.response` is the only event that carries what
//! the call cost. When the broker refuses it for its size, the run ends on
//! a `payload_too_large` `failed` (#828), whose totals hold the call's
//! cost; but no cost report reads a `failed`. They sum the calls' own
//! events (`projection/store/costs.rs`), so `fq costs` missed a call that
//! was made and paid for.
//!
//! The run now publishes, in the refused event's place, the very event
//! less its parts, saying so, and then ends as before. These tests hold
//! the call's cost to the stream and the cost reports, once: live, after a
//! stop at the event that goes out in its place, and on a resume under a
//! broker whose limit was lowered after the whole event went out.
//!
//! The runs make one billed call, whose answer is an outcome report twice
//! the broker's limit. They use the harness of the lost failure
//! (`lost_failure.rs`), whose recording sink keeps every copy it is given,
//! as the stream does once the broker's duplicate window has passed.

use super::lost_failure::{World, a_world, assert_same_event, cost_of, usage};
use super::*;
use crate::bus::BusError;
use crate::control_plane::projection::store::ProjectionStore;
use crate::control_plane::store::ControlPlaneStore;
use crate::db::RuntimeDbPaths;
use crate::test_support::oracle::{assert_valid_trace, check_resume_trace};
use crate::views::Views;

/// The broker's `max_payload` in these runs.
const LIMIT: usize = 64 * 1024;

/// What the run's one call is billed for, tokens in and out.
const CALL: (u32, u32) = (10_000, 2_000);

/// The publishes before the call's outcome: `triggered`, `llm.request`
/// and `llm.dispatched`. The broker refuses the call's whole
/// `llm.response`, which the sink does not count, so the publish numbered
/// 3 is what goes out in its place.
const IN_ITS_PLACE: usize = 3;

/// A model whose one answer is an outcome report with a summary twice the
/// broker's limit.
fn model() -> FixtureClient {
    let llm = FixtureClient::new();
    llm.push_response(canned(&"s".repeat(2 * LIMIT), CALL.0, CALL.1));
    llm
}

/// What the call was billed.
fn billed() -> f64 {
    cost_of(usage(CALL.0, CALL.1))
}

/// A world whose broker takes no event over [`LIMIT`].
async fn a_limited_world() -> World {
    let world = a_world().await;
    world.sink.set_max_payload(LIMIT);
    world
}

fn kinds(events: &[Event]) -> Vec<&str> {
    events
        .iter()
        .map(|event| event.payload.event_type())
        .collect()
}

/// The call's whole `llm.response`, the one the broker refused: the first
/// event the sink refused.
fn the_whole_response(world: &World) -> Event {
    let refused = world.sink.refused();
    let whole = refused.first().expect("the broker refused an event");
    assert_eq!(
        whole.payload.event_type(),
        "llm_response",
        "the event refused is the call's llm.response"
    );
    whole.clone()
}

/// The size the broker measured `event` at: its JSON and the header the
/// bus sends with it.
fn wire_size(event: &Event) -> u64 {
    let body = serde_json::to_vec(event).unwrap();
    crate::bus::size::wire_len(event, body.len()) as u64
}

/// Every copy on the stream of what went out in place of `whole`, the
/// call's `llm.response` a broker with a `max_payload` of `limit` refused.
/// Each is the one event: `whole` less its parts, saying how large `whole`
/// was and the limit it passed, with everything else `whole` carries, its
/// `event_id`, parent and cost included. Fails when there is none.
pub(super) fn copies_in_its_place(events: &[Event], whole: &Event, limit: usize) -> Vec<Event> {
    let EventPayload::LlmResponse(response) = &whole.payload else {
        panic!(
            "the refused event is the call's llm.response: {}",
            whole.payload.event_type()
        );
    };
    let copies: Vec<Event> = events
        .iter()
        .filter(|event| {
            matches!(&event.payload, EventPayload::LlmResponse(r) if r.call_id == response.call_id)
        })
        .cloned()
        .collect();
    let Some(first) = copies.first() else {
        panic!(
            "the call's usage and cost are on the stream, in its llm.response without its \
             parts: {:?}",
            kinds(events)
        );
    };
    for copy in &copies[1..] {
        assert_same_event(copy, first, "every copy on the stream is the one event");
    }
    let mut expected = serde_json::to_value(whole).unwrap();
    expected["payload"]["payload"]["parts"] = json!([]);
    expected["payload"]["payload"]["parts_withheld"] = json!({
        "size_bytes": wire_size(whole),
        "limit_bytes": limit,
    });
    assert_eq!(
        serde_json::to_value(first).unwrap(),
        expected,
        "the refused llm.response, less its parts, saying why"
    );
    copies
}

/// The one `failed` on the stream: the refusal's, naming the call's
/// `llm.response` at its whole size, chained on from what went out in its
/// place, and carrying the call's cost in its totals.
fn assert_the_run_ended_on_the_refusal(events: &[Event], whole: &Event, in_its_place: &Event) {
    let failed: Vec<&Event> = events
        .iter()
        .filter(|event| matches!(event.payload, EventPayload::Failed(_)))
        .collect();
    let [failed] = &failed[..] else {
        panic!("one failed: {:?}", kinds(events));
    };
    let EventPayload::Failed(payload) = &failed.payload else {
        unreachable!()
    };
    assert!(
        matches!(
            payload.error_kind,
            crate::events::FailureKind::PayloadTooLarge
        ) && matches!(payload.phase, crate::events::FailurePhase::LlmResponse),
        "the refusal's failed: {payload:?}"
    );
    assert_eq!(
        payload.detail,
        Some(crate::events::FailureDetail::PayloadTooLarge {
            event_type: crate::events::EventKind::LlmResponse,
            size_bytes: wire_size(whole),
            limit_bytes: LIMIT as u64,
        }),
        "the detail names the whole llm.response"
    );
    assert_eq!(
        failed.envelope.parent_event_id,
        Some(in_its_place.envelope.event_id),
        "the failed chains on from what went out in the response's place"
    );
    let totals = payload.partial_totals;
    assert!(
        (totals.total_cost - billed()).abs() < 1e-12 && totals.total_llm_calls == 1,
        "the run's totals: {totals:?}"
    );
}

/// What the cost reports read once the projection has folded every event
/// on the stream, copies included: the call's cost, once, in each of
/// `cost_of_invocation`, `cost_summary` and what `fq costs` and its
/// per-agent drill-down read (`Views::costs`, `Views::agent_costs`).
async fn assert_the_cost_reports_count_the_call_once(world: &World, events: &[Event]) {
    let paths = RuntimeDbPaths::under(world.dir.path());
    let projection = ProjectionStore::open(&paths.projection).await.unwrap();
    for (seq, event) in events.iter().enumerate() {
        projection
            .insert_event(event, Some(seq as u64))
            .await
            .unwrap();
    }
    let invocation_id = world.invocation_id().to_string();
    let agent = world.agent.id().as_str();
    let close = |figure: f64| (figure - billed()).abs() < 1e-12;

    let run = projection
        .cost_of_invocation(&invocation_id)
        .await
        .unwrap()
        .unwrap_or_else(|| {
            panic!(
                "cost_of_invocation: the run's cost is on record, ${} billed for its one call",
                billed()
            )
        });
    assert!(
        close(run.total_cost)
            && run.event_count == 1
            && (run.total_input_tokens, run.total_output_tokens)
                == (i64::from(CALL.0), i64::from(CALL.1)),
        "cost_of_invocation: the call, once: {run:?}"
    );
    let agents = projection.cost_summary(Some(agent), None).await.unwrap();
    let [summary] = &agents[..] else {
        panic!("cost_summary: one agent: {agents:?}");
    };
    assert!(
        close(summary.total_cost) && summary.event_count == 1,
        "cost_summary: the call, once: {summary:?}"
    );

    ControlPlaneStore::open(&paths.control_plane).await.unwrap();
    let views = Views::open(&paths).await.unwrap();
    let report = views.costs(None, None, false).await.unwrap();
    assert!(
        close(report.total_cost),
        "fq costs reads ${}, billed ${}",
        report.total_cost,
        billed()
    );
    let detail = views
        .agent_costs(agent, None, 10)
        .await
        .unwrap()
        .expect("fq costs has the agent");
    let [invocation] = &detail.invocations[..] else {
        panic!("fq costs: one run: {:?}", detail.invocations);
    };
    assert!(
        close(invocation.total_cost) && invocation.event_count == 1,
        "fq costs: the run's cost, once: {invocation:?}"
    );
}

/// **Red before issue 1017.** The broker refuses the call's
/// `llm.response` for its size. The run publishes the very event less its
/// parts in its place, then ends on the refusal's `failed`, as before.
/// The call's cost is on the stream, and every cost report counts it once.
#[tokio::test]
async fn a_response_too_large_for_the_broker_goes_out_without_its_parts() {
    let world = a_limited_world().await;
    let outcome = world.run_with(&model()).await;
    assert!(
        matches!(
            outcome,
            Err(ExecutorError::InvocationFailed {
                kind: crate::events::FailureKind::PayloadTooLarge,
                ..
            })
        ),
        "the refusal ends the run: {outcome:?}"
    );
    let events = world.sink.events();
    assert_the_cost_reports_count_the_call_once(&world, &events).await;

    let whole = the_whole_response(&world);
    assert_eq!(world.sink.refused().len(), 1, "the broker refused it alone");
    let copies = copies_in_its_place(&events, &whole, LIMIT);
    let [in_its_place] = &copies[..] else {
        panic!("one copy: {copies:?}");
    };
    assert_eq!(
        kinds(&events),
        [
            "triggered",
            "llm_request",
            "llm_dispatched",
            "llm_response",
            "failed",
            "invocation_archived",
        ],
        "the run's events"
    );
    assert_the_run_ended_on_the_refusal(&events, &whole, in_its_place);
    assert_valid_trace(&events);
}

/// **Red before issue 1017.** What goes out in the response's place
/// reached the stream, and the run never learned it: the broker stored it
/// and the acknowledgement was lost, or the daemon stopped before the run
/// acted on it. The run is left in flight. Its row still keeps the whole
/// `llm.response`, which a resume measures before it publishes it: it is
/// still too large, so the same event goes out in its place again, the
/// same `event_id`, and the run ends on the refusal. The projection keeps
/// one row for the two copies, and the cost reports count the call once.
#[tokio::test]
async fn a_stop_after_the_response_went_out_without_its_parts_counts_it_once() {
    let world = a_limited_world().await;
    world.sink.lose_ack_at(IN_ITS_PLACE);
    let outcome = world.run_with(&model()).await;
    let events = world.sink.events();
    let whole = the_whole_response(&world);
    assert_eq!(
        copies_in_its_place(&events, &whole, LIMIT).len(),
        1,
        "out in its place before the stop"
    );
    assert!(
        matches!(outcome, Err(ExecutorError::Bus(BusError::Publish(_)))),
        "the stop: {outcome:?}"
    );

    let from = events.len();
    world.sink.clear_fault();
    let resumed = world
        .runner
        .resume(&world.agent, &FixtureClient::new(), world.invocation_id())
        .await;
    assert!(
        matches!(
            resumed,
            Err(ExecutorError::InvocationFailed {
                kind: crate::events::FailureKind::PayloadTooLarge,
                ..
            })
        ),
        "the resume ends the run on the refusal: {resumed:?}"
    );
    let events = world.sink.events();
    assert_eq!(
        kinds(&events[from..]),
        ["llm_response", "failed", "invocation_archived"],
        "the resume's events"
    );
    let copies = copies_in_its_place(&events, &whole, LIMIT);
    assert_eq!(copies.len(), 2, "the resume's copy is the second");
    assert_the_run_ended_on_the_refusal(&events, &whole, &copies[1]);
    assert_the_cost_reports_count_the_call_once(&world, &events).await;
    if let Err(violations) = check_resume_trace(&events[from..]) {
        panic!("the resume's trace: {violations:?}");
    }
}

/// **Red before issue 1017.** The daemon stops after the response went out
/// without its parts and before the run's row is marked finished: the
/// write of the mark fails, as it does when the daemon stops first, and
/// the run is left in flight. The row still keeps the whole response, so
/// the next start measures it, publishes the same event less its parts
/// again and ends the run on the same refusal, as the live run would have.
/// Had the row let its copy go, that start would find nothing owed, replay
/// the call, and go on with an answer the stream never held, here to
/// completion, since the answer is an outcome report.
#[tokio::test]
async fn a_stop_before_the_runs_mark_ends_the_resume_on_the_same_refusal() {
    let world = a_limited_world().await;
    let db = world.worker_db().await;
    sqlx::query(
        "CREATE TRIGGER the_daemon_stops \
         BEFORE UPDATE OF terminal_outcome ON invocation_state \
         WHEN NEW.terminal_at IS NOT NULL \
         BEGIN SELECT RAISE(ABORT, 'the daemon stopped'); END",
    )
    .execute(&db)
    .await
    .unwrap();
    let outcome = world.run_with(&model()).await;
    sqlx::query("DROP TRIGGER the_daemon_stops")
        .execute(&db)
        .await
        .unwrap();
    db.close().await;
    let events = world.sink.events();
    let whole = the_whole_response(&world);
    assert_eq!(
        copies_in_its_place(&events, &whole, LIMIT).len(),
        1,
        "out in its place before the stop"
    );
    assert!(
        matches!(outcome, Err(ExecutorError::WorkerStore(_))),
        "the stop: {outcome:?}"
    );

    let from = events.len();
    let resumed = world
        .runner
        .resume(&world.agent, &model(), world.invocation_id())
        .await;
    assert!(
        matches!(
            resumed,
            Err(ExecutorError::InvocationFailed {
                kind: crate::events::FailureKind::PayloadTooLarge,
                ..
            })
        ),
        "the resume ends the run on the same refusal: {resumed:?}"
    );
    let events = world.sink.events();
    assert_eq!(
        kinds(&events[from..]),
        ["llm_response", "failed", "invocation_archived"],
        "the resume's events"
    );
    let copies = copies_in_its_place(&events, &whole, LIMIT);
    assert_eq!(copies.len(), 2, "the resume's copy is the second");
    assert_the_run_ended_on_the_refusal(&events, &whole, &copies[1]);
    assert_the_cost_reports_count_the_call_once(&world, &events).await;
}

/// **Red before issue 1017.** The broker is away when what goes in the
/// response's place is published: that publish fails, and the run is left
/// in flight with the call's cost on no event. The next start publishes
/// it, then ends the run on the refusal.
#[tokio::test]
async fn a_fault_at_the_response_without_its_parts_leaves_it_to_the_resume() {
    let world = a_limited_world().await;
    // Counted per invocation, after the size check: the whole response is
    // refused for its size first, and the fault falls on the next publish.
    world.sink.fail_publish_at_invocation_count(IN_ITS_PLACE);
    let outcome = world.run_with(&model()).await;
    let from = world.sink.events().len();
    world.sink.clear_fault();
    let resumed = world
        .runner
        .resume(&world.agent, &FixtureClient::new(), world.invocation_id())
        .await;
    let events = world.sink.events();
    let whole = the_whole_response(&world);
    let copies = copies_in_its_place(&events, &whole, LIMIT);
    assert_eq!(copies.len(), 1, "published once, by the resume");
    assert!(
        matches!(outcome, Err(ExecutorError::Bus(BusError::Publish(_)))),
        "the fault: {outcome:?}"
    );
    assert!(
        matches!(
            resumed,
            Err(ExecutorError::InvocationFailed {
                kind: crate::events::FailureKind::PayloadTooLarge,
                ..
            })
        ),
        "the resume ends the run on the refusal: {resumed:?}"
    );
    assert_eq!(
        kinds(&events[from..]),
        ["llm_response", "failed", "invocation_archived"],
        "the resume's events"
    );
    assert_the_run_ended_on_the_refusal(&events, &whole, &copies[0]);
    assert_the_cost_reports_count_the_call_once(&world, &events).await;
}

/// The whole `llm.response` reached the stream, under a broker that took
/// it, and the acknowledgement was lost. The broker then comes back with a
/// lower limit, and the resume finds the kept response too large: what it
/// publishes in its place has the whole event's `event_id`, so the
/// projection keeps one row for the two, and the cost reports count the
/// call once. One published under an `event_id` of its own would count it
/// twice.
#[tokio::test]
async fn a_resume_under_a_lower_limit_counts_a_response_that_went_out_whole_once() {
    let world = a_world().await;
    world.sink.lose_ack_at(IN_ITS_PLACE);
    let outcome = world.run_with(&model()).await;
    assert!(
        matches!(outcome, Err(ExecutorError::Bus(BusError::Publish(_)))),
        "the stop: {outcome:?}"
    );
    let events = world.sink.events();
    let whole = events[IN_ITS_PLACE].clone();
    assert_eq!(
        whole.payload.event_type(),
        "llm_response",
        "the whole response went out"
    );

    world.sink.clear_fault();
    world.sink.set_max_payload(LIMIT);
    let resumed = world
        .runner
        .resume(&world.agent, &FixtureClient::new(), world.invocation_id())
        .await;
    assert!(
        matches!(
            resumed,
            Err(ExecutorError::InvocationFailed {
                kind: crate::events::FailureKind::PayloadTooLarge,
                ..
            })
        ),
        "the resume ends the run on the refusal: {resumed:?}"
    );
    let events = world.sink.events();
    let EventPayload::LlmResponse(response) = &whole.payload else {
        unreachable!()
    };
    for copy in events.iter().filter(|event| {
        matches!(&event.payload, EventPayload::LlmResponse(r) if r.call_id == response.call_id)
    }) {
        assert_eq!(
            copy.envelope.event_id, whole.envelope.event_id,
            "every llm.response of the call on the stream has the one event_id"
        );
    }
    assert_the_cost_reports_count_the_call_once(&world, &events).await;
}

/// The run ended on the refusal, so its row is finished. It keeps, as its
/// copy of the call's `llm.response`, the event that went out without its
/// parts, which is what says, to a resume, that the live run met the
/// refusal; the answer itself stays in the row's `response`. Nothing
/// resumes a run that has ended, so nothing publishes the copy again.
#[tokio::test]
async fn an_ended_runs_row_keeps_its_response_without_parts_and_nothing_publishes_it() {
    let world = a_limited_world().await;
    let outcome = world.run_with(&model()).await;
    assert!(
        matches!(outcome, Err(ExecutorError::InvocationFailed { .. })),
        "the refusal ends the run: {outcome:?}"
    );
    let whole = the_whole_response(&world);
    let invocation_id = world.invocation_id();
    let kept = world
        .store
        .unpublished_llm_responses(&invocation_id.to_string())
        .await
        .unwrap();
    let [(_, stored)] = &kept[..] else {
        panic!("the row keeps a copy: {kept:?}");
    };
    assert_same_event(
        &Event::from_wire(stored.as_bytes()).unwrap(),
        &copies_in_its_place(&world.sink.events(), &whole, LIMIT)[0],
        "the row keeps the llm.response that went out without its parts",
    );
    let rows = world
        .store
        .list_llm_dispatches_for_invocation(&invocation_id.to_string())
        .await
        .unwrap();
    let [row] = &rows[..] else {
        panic!("one call: {rows:?}");
    };
    assert!(
        row.response
            .as_deref()
            .is_some_and(|response| response.contains(&"s".repeat(2 * LIMIT))),
        "the answer stays in the row's response"
    );
    assert!(
        world
            .store
            .find_in_flight_invocations()
            .await
            .unwrap()
            .is_empty(),
        "nothing for the next start to resume"
    );
    let before = world.sink.events().len();
    let resumed = world
        .runner
        .resume(&world.agent, &FixtureClient::new(), invocation_id)
        .await;
    assert!(
        matches!(
            resumed,
            Err(ExecutorError::Resume(ResumeError::AlreadyTerminal { .. }))
        ),
        "a resume refuses the ended run: {resumed:?}"
    );
    assert_eq!(world.sink.events().len(), before, "and publishes nothing");
}

// What a resume does with a run whose response went out without its parts,
// and a broker that refuses that event too (the review of PR 1201).
mod resume;

// A drop of a run whose response went out without its parts (issue 1169).
mod dropped;
