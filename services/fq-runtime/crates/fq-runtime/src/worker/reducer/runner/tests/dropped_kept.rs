//! What a drop publishes before it goes out, and the totals it carries,
//! from the runner's side (issue 1169): `ReducerRunner::before_drop`, on
//! the harness of the lost failure (`lost_failure.rs`). Its recording sink
//! keeps every copy it is given, as the stream does once the broker's
//! duplicate window has passed, so a copy published twice is checked where
//! the window no longer helps: in the projection the cost reports read.
//! The daemon's drop handler is driven end to end, on a real broker, in
//! `fq-daemon`'s `operator_surface/drop_command/tests/kept.rs`.

use std::sync::Arc;

use tokio::sync::Notify;

use super::lost_failure::{World, a_world, assert_same_event, cost_of, usage};
use super::*;
use crate::control_plane::projection::store::ProjectionStore;
use crate::events::RecordedTotals;
use crate::worker::reducer::rounds::totals_of_wal_rows;

/// What the run's one call is billed for, tokens in and out.
const BILLED: (u32, u32) = (10_000, 2_000);

/// The run's publishes: `triggered`, then its call's `llm.request`,
/// `llm.dispatched` and, fourth, the event that carries the call's cost.
const THE_CALLS_COST_EVENT: usize = 3;

/// A model whose one answer reports the outcome, billed `BILLED`.
fn the_outcome() -> FixtureClient {
    let llm = FixtureClient::new();
    llm.push_response(canned("done", BILLED.0, BILLED.1));
    llm
}

/// The run's totals as its rows record them.
async fn recorded(world: &World) -> RecordedTotals {
    let id = world.invocation_id().to_string();
    let llms = world
        .store
        .list_llm_dispatches_for_invocation(&id)
        .await
        .unwrap();
    let tools = world
        .store
        .list_tool_dispatches_for_invocation(&id)
        .await
        .unwrap();
    totals_of_wal_rows(&llms, &tools).into()
}

/// The `llm.response`s the run's rows still keep.
async fn kept(world: &World) -> Vec<(String, String)> {
    world
        .store
        .unpublished_llm_responses(&world.invocation_id().to_string())
        .await
        .unwrap()
}

/// The run stopped at the publish of its call's `llm.response`, which the
/// call's row keeps; then the fault is over.
async fn stopped_at_its_response(world: &World) {
    world.sink.fail_publish_at(THE_CALLS_COST_EVENT);
    let outcome = world.run_with(&the_outcome()).await;
    world.sink.clear_fault();
    assert!(
        matches!(outcome, Err(ExecutorError::Bus(_))),
        "the stop: {outcome:?}"
    );
    assert_eq!(kept(world).await.len(), 1, "the call's row keeps its event");
}

/// The call's `llm.response` reached the stream, and the run never learned
/// it: the broker stored it and the acknowledgement was lost. The drop
/// cannot tell this from a publish that was lost, and publishes it again:
/// the same event, which the projection, an upsert on `event_id`, counts
/// once past the broker's window. The row lets its copy go once it is out,
/// and the drop's totals are what the rows record: the call, at its cost.
#[tokio::test]
async fn a_kept_response_that_had_landed_goes_out_again_and_counts_once() {
    let world = a_world().await;
    world.sink.lose_ack_at(THE_CALLS_COST_EVENT);
    let outcome = world.run_with(&the_outcome()).await;
    assert!(
        matches!(outcome, Err(ExecutorError::Bus(_))),
        "the stop: {outcome:?}"
    );

    let totals = world
        .runner
        .before_drop(world.invocation_id())
        .await
        .expect("what the rows keep goes out");

    let events = world.sink.events();
    let copies: Vec<&Event> = events
        .iter()
        .filter(|event| matches!(event.payload, EventPayload::LlmResponse(_)))
        .collect();
    let [first, second] = copies[..] else {
        panic!("the landed copy and the drop's: {copies:?}");
    };
    assert_same_event(second, first, "the drop publishes the very event again");
    assert!(kept(&world).await.is_empty(), "the row lets its copy go");

    let billed = cost_of(usage(BILLED.0, BILLED.1));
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
        .cost_of_invocation(&world.invocation_id().to_string())
        .await
        .unwrap()
        .expect("the run's cost is on record");
    assert!(
        (run.total_cost - billed).abs() < 1e-12 && run.event_count == 1,
        "the projection counts the call once, at {billed}: {run:?}"
    );
    assert_eq!(totals, Some(recorded(&world).await), "the rows' totals");
    assert_eq!(
        totals.map(|totals| (totals.total_llm_calls, totals.total_tool_calls)),
        Some((1, 0))
    );
}

/// A model whose one call waits until the test lets it answer.
struct HeldCall {
    entered: Notify,
    release: Notify,
}

#[async_trait::async_trait]
impl crate::llm::LlmClient for HeldCall {
    async fn chat(
        &self,
        _request: crate::llm::ChatRequest,
    ) -> Result<ChatResponse, crate::llm::LlmError> {
        self.entered.notify_one();
        self.release.notified().await;
        Ok(canned("done", BILLED.0, BILLED.1))
    }
}

/// A run this runner is driving finishes the step it is on after the drop
/// goes out, so its rows still move: a drop of it publishes nothing for
/// it, and says nothing of its totals.
#[tokio::test]
async fn a_drop_of_a_run_this_runner_is_driving_publishes_nothing_and_says_no_totals() {
    let world = a_world().await;
    let model = Arc::new(HeldCall {
        entered: Notify::new(),
        release: Notify::new(),
    });
    let run = world.runner.run(
        &world.agent,
        model.as_ref(),
        TriggerSource::Manual,
        None,
        json!("go"),
    );
    let during = async {
        model.entered.notified().await;
        let before = world.sink.events().len();
        let answer = world.runner.before_drop(world.invocation_id()).await;
        let published = world.sink.events().len() - before;
        model.release.notify_one();
        (answer, published)
    };
    let (outcome, (answer, published)) = tokio::join!(run, during);
    assert!(
        matches!(answer, Ok(None)),
        "no totals for a run being driven: {answer:?}"
    );
    assert_eq!(published, 0, "nothing published for it");
    assert!(
        matches!(outcome, Ok(InvocationOutcome::Completed { .. })),
        "the run goes on: {outcome:?}"
    );
}

/// A run that has ended: its own ending carries its totals, and its rows
/// keep nothing a resume would publish. A drop of it publishes nothing,
/// and says nothing of its totals.
#[tokio::test]
async fn a_drop_of_a_run_that_has_ended_publishes_nothing_and_says_no_totals() {
    let world = a_world().await;
    let outcome = world.run_with(&the_outcome()).await;
    assert!(
        matches!(outcome, Ok(InvocationOutcome::Completed { .. })),
        "the run completes: {outcome:?}"
    );
    let before = world.sink.events().len();

    let answer = world.runner.before_drop(world.invocation_id()).await;

    assert!(
        matches!(answer, Ok(None)),
        "no totals for a run that has ended: {answer:?}"
    );
    assert_eq!(world.sink.events().len(), before, "nothing published");
}

/// A run with no row here: nothing is published, and no totals are known.
#[tokio::test]
async fn a_drop_of_a_run_with_no_row_here_publishes_nothing_and_says_no_totals() {
    let world = a_world().await;

    let answer = world.runner.before_drop(Uuid::now_v7()).await;

    assert!(matches!(answer, Ok(None)), "{answer:?}");
    assert!(world.sink.events().is_empty(), "nothing published");
}

/// A run deferred for a rate limit: its call's `llm.failure` went out
/// before the deferral was stamped on the call's row, which keeps the
/// event for good. A drop of the run does not publish it again; its
/// totals are what the rows record.
#[tokio::test]
async fn a_drop_of_a_deferred_run_does_not_publish_its_rate_limits_failure_again() {
    let world = a_world().await;
    let llm = FixtureClient::new();
    llm.push_error(crate::llm::LlmError::RateLimited {
        model: "claude-haiku".into(),
        retry_after: Some(Duration::from_secs(600)),
    });
    let outcome = world.run_with(&llm).await;
    assert!(
        matches!(outcome, Ok(InvocationOutcome::Deferred { .. })),
        "the run is deferred: {outcome:?}"
    );
    let failures = |events: &[Event]| {
        events
            .iter()
            .filter(|event| matches!(event.payload, EventPayload::LlmFailure(_)))
            .count()
    };
    assert_eq!(failures(&world.sink.events()), 1, "the 429 went out");

    let totals = world
        .runner
        .before_drop(world.invocation_id())
        .await
        .expect("the drop goes ahead");

    assert_eq!(
        failures(&world.sink.events()),
        1,
        "the deferral's llm.failure is not published again"
    );
    assert_eq!(totals, Some(recorded(&world).await), "the rows' totals");
}

/// The kept `llm.response` is larger than the broker takes: the stop fell
/// at its publish, before the broker could refuse it. The drop measures it
/// first, as a resume does: the event goes out without its parts,
/// carrying the call's usage and cost (issue 1017), and the run ends on
/// the refusal's `failed`, which carries its totals, rather than lose the
/// event in silence. That `failed` is the run's own ending, and the drop
/// says nothing of the totals it carries.
#[tokio::test]
async fn a_kept_response_too_large_for_the_broker_ends_the_run_on_the_refusal() {
    const LIMIT: usize = 64 * 1024;
    let world = a_world().await;
    world.sink.set_max_payload(LIMIT);
    let llm = FixtureClient::new();
    llm.push_response(canned(&"s".repeat(2 * LIMIT), BILLED.0, BILLED.1));
    world.sink.fail_publish_at(THE_CALLS_COST_EVENT);
    let outcome = world.run_with(&llm).await;
    world.sink.clear_fault();
    assert!(
        matches!(outcome, Err(ExecutorError::Bus(_))),
        "the stop: {outcome:?}"
    );
    let from = world.sink.events().len();

    let answer = world.runner.before_drop(world.invocation_id()).await;

    assert!(
        matches!(answer, Ok(None)),
        "the run ended on its own failed: {answer:?}"
    );
    let events = world.sink.events();
    let kinds: Vec<&str> = events[from..]
        .iter()
        .map(|event| event.payload.event_type())
        .collect();
    assert_eq!(
        kinds,
        ["llm_response", "failed", "invocation_archived"],
        "what went out"
    );
    let EventPayload::LlmResponse(response) = &events[from].payload else {
        unreachable!()
    };
    assert!(
        response.parts.is_empty()
            && response.parts_withheld.is_some()
            && events[from].envelope.cost.is_some(),
        "the response went out without its parts, with its cost: {:?}",
        response.parts_withheld
    );
    let EventPayload::Failed(failed) = &events[from + 1].payload else {
        unreachable!()
    };
    assert_eq!(
        RecordedTotals::from(failed.partial_totals),
        recorded(&world).await,
        "the refusal's failed carries the run's totals"
    );
    assert!(
        world
            .store
            .find_in_flight_invocations()
            .await
            .unwrap()
            .is_empty(),
        "the run has ended"
    );
}

/// The drop's publish of a kept `llm.response` fails: the error is the
/// drop's, which then publishes nothing of its own, and the row keeps its
/// copy for a later drop or start.
#[tokio::test]
async fn a_kept_event_the_drop_cannot_publish_stays_kept() {
    let world = a_world().await;
    stopped_at_its_response(&world).await;
    world.sink.fail_publish_at(world.sink.events().len());

    let answer = world.runner.before_drop(world.invocation_id()).await;

    assert!(
        matches!(answer, Err(ExecutorError::Bus(_))),
        "the publish's error: {answer:?}"
    );
    assert_eq!(kept(&world).await.len(), 1, "the row keeps its copy");
}

/// A row whose agent id no event can carry was written by hand. A drop of
/// its run goes ahead, as it always has, publishing nothing for it and
/// saying nothing of its totals.
#[tokio::test]
async fn a_row_naming_no_valid_agent_publishes_nothing_and_says_no_totals() {
    let world = a_world().await;
    stopped_at_its_response(&world).await;
    let db = world.worker_db().await;
    sqlx::query("UPDATE invocation_state SET agent_id = 'not an agent id'")
        .execute(&db)
        .await
        .unwrap();
    db.close().await;
    let before = world.sink.events().len();

    let answer = world.runner.before_drop(world.invocation_id()).await;

    assert!(matches!(answer, Ok(None)), "{answer:?}");
    assert_eq!(world.sink.events().len(), before, "nothing published");
}
