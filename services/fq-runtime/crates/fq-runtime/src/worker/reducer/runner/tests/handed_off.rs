//! What the archive sweeper publishes before it hands off the row of a run
//! someone else finished (issue 1199), on the harness of the lost failure
//! (`lost_failure.rs`).
//!
//! A run whose drive ended at the publish of its last call's `llm.response`
//! or `llm.failure` keeps that event on the call's row, and the call's cost
//! is on no event until something publishes it. An operator's drop folded
//! into this worker's store marks the run's row finished, so no resume
//! comes. Here the drop is folded as the coordination consumer folds one
//! that another daemon published, or one that arrived after the run's live
//! step: the row is marked, and nothing was published for it first. The
//! sweeper's passes follow, with no acknowledgement of the archive.
//!
//! The recording sink keeps every copy it is given, as the stream does once
//! the broker's duplicate window has passed, so a copy published twice is
//! seen. The live drop and the drop another daemon handled, folded by the
//! coordination consumer on a real broker, are in `dropped_end_to_end.rs`.
//! The last tests here ask the runner directly, for the rows the sweeper
//! never asks about.

use std::collections::HashSet;

use tokio::sync::Notify;

use super::lost_failure::{World, a_world, assert_same_event, cost_of, usage};
use super::*;
use crate::control_plane::projection::store::ProjectionStore;
use crate::worker::{ArchiveRetrySweeper, HandOff, KeptEvents};

/// What the run's one call is billed for, tokens in and out.
const BILLED: (u32, u32) = (10_000, 2_000);

/// What an empty answer is billed for: its prompt.
const EMPTY_PROMPT: u32 = 1_000;

/// The run's publishes: `triggered`, then its call's `llm.request`,
/// `llm.dispatched` and, fourth, the event that carries the call's cost;
/// then, for a call that fails, the run's `failed` and its archive.
const THE_CALLS_COST_EVENT: usize = 3;
const THE_RUNS_ARCHIVE: usize = 5;

/// A model whose one answer reports the outcome, billed `BILLED`.
fn the_outcome() -> FixtureClient {
    let llm = FixtureClient::new();
    llm.push_response(canned("done", BILLED.0, BILLED.1));
    llm
}

/// A model whose one answer is empty, billed for its prompt: an agent turn
/// that fails, and ends its run (#447).
fn an_empty_answer() -> FixtureClient {
    let llm = FixtureClient::new();
    llm.push_response(ChatResponse {
        parts: vec![],
        stop_reason: StopReason::EndTurn,
        usage: usage(EMPTY_PROMPT, 0),
        reported_cost_usd: None,
    });
    llm
}

/// The run's drive ends at the publish of its call's cost event, which is
/// of `kind` and which the call's row keeps; then the fault is over.
/// Returns the event the row keeps.
async fn stopped_at_its_cost(world: &World, llm: &FixtureClient, kind: &str) -> Event {
    world.sink.fail_publish_at(THE_CALLS_COST_EVENT);
    let outcome = world.run_with(llm).await;
    world.sink.clear_fault();
    assert!(
        matches!(outcome, Err(ExecutorError::Bus(_))),
        "the stop: {outcome:?}"
    );
    let refused = world.sink.refused();
    let [lost] = &refused[..] else {
        panic!("one publish was refused: {refused:?}");
    };
    assert_eq!(
        lost.payload.event_type(),
        kind,
        "the publish the stop fell at"
    );
    lost.clone()
}

/// The drop is folded into this worker's store, as the coordination
/// consumer folds it: the run's row is marked finished, and nothing the
/// rows keep was published first.
async fn the_drop_is_folded(world: &World) {
    let marked = world
        .store
        .mark_invocation_operator_terminal(&world.invocation_id().to_string(), "failed", 1_000)
        .await
        .unwrap();
    assert_eq!(marked, 1, "the drop marks the run's row");
}

/// This worker's archive sweeper, publishing through the run's sink, beside
/// the run's runner.
fn the_sweeper(world: &World) -> ArchiveRetrySweeper {
    ArchiveRetrySweeper::new_with_sink(
        world.sink.clone() as Arc<dyn EventSink>,
        test_worker_id(),
        world.store.clone(),
        world.runner.clone(),
    )
}

/// One pass of `sweeper`, and the types of what it published.
async fn a_pass(world: &World, sweeper: &ArchiveRetrySweeper) -> Vec<&'static str> {
    let from = world.sink.events().len();
    sweeper
        .sweep_once(&mut HashSet::new())
        .await
        .expect("a pass of the sweeper");
    world.sink.events()[from..]
        .iter()
        .map(|event| event.payload.event_type())
        .collect()
}

/// The copies of `kept` the sink holds, and the one event they all are.
fn copies_of(world: &World, kept: &Event) -> usize {
    let copies: Vec<Event> = world
        .sink
        .events()
        .into_iter()
        .filter(|event| event.envelope.event_id == kept.envelope.event_id)
        .collect();
    for copy in &copies {
        assert_same_event(copy, kept, "every copy is the event the row kept");
    }
    copies.len()
}

/// The projection folded from every event the sink holds, copies included,
/// gives the run `billed`, once, from one event.
async fn assert_counted_once(world: &World, billed: f64) {
    let projection = ProjectionStore::open(&world.dir.path().join("projection.db"))
        .await
        .unwrap();
    for (seq, event) in world.sink.events().iter().enumerate() {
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
    let agents = projection
        .cost_summary(Some(world.agent.id().as_str()), None)
        .await
        .unwrap();
    let [agent] = &agents[..] else {
        panic!("one agent's costs: {agents:?}");
    };
    assert!(
        (agent.total_cost - billed).abs() < 1e-12,
        "fq costs reads {} for the agent, billed {billed}",
        agent.total_cost
    );
}

/// **Red before issue 1199.** The run's one call, an agent turn, comes back
/// empty and is billed for its prompt; its row keeps its `llm.failure`,
/// whose publish the stop lost. The drop is folded with nothing published
/// first. The sweeper's first pass publishes that very event, then the
/// run's archive. Its second, the archive still unacknowledged, publishes
/// the archive alone: an agent turn's row keeps its `llm.failure` for good,
/// and the sweeper publishes what the rows keep only before the run's first
/// archive, so the call is not published again on every pass.
#[tokio::test]
async fn a_dropped_runs_kept_failure_goes_out_once_before_its_archive() {
    let world = a_world().await;
    let kept = stopped_at_its_cost(&world, &an_empty_answer(), "llm_failure").await;
    the_drop_is_folded(&world).await;
    let sweeper = the_sweeper(&world);

    assert_eq!(
        a_pass(&world, &sweeper).await,
        ["llm_failure", "invocation_archived"],
        "the first pass: the kept event, then the archive"
    );
    assert_eq!(
        a_pass(&world, &sweeper).await,
        ["invocation_archived"],
        "the second pass: the archive alone"
    );
    assert_eq!(copies_of(&world, &kept), 1, "the kept event went out once");
    assert_counted_once(&world, cost_of(usage(EMPTY_PROMPT, 0))).await;
}

/// **Red before issue 1199.** The run's one call succeeds, billed; its row
/// keeps its `llm.response`, whose publish the stop lost. The drop is
/// folded with nothing published first. The broker is down for the
/// sweeper's first pass: its publish of the kept event fails, and the pass
/// ends there, before the run's archive, with the row keeping its copy. The
/// next pass publishes the kept event, then the archive, and the row lets
/// its copy go.
#[tokio::test]
async fn a_kept_response_the_sweeper_cannot_publish_holds_back_the_archive() {
    let world = a_world().await;
    let kept = stopped_at_its_cost(&world, &the_outcome(), "llm_response").await;
    the_drop_is_folded(&world).await;
    let sweeper = the_sweeper(&world);
    let id = world.invocation_id().to_string();
    let published = world.sink.events().len();
    world.sink.fail_publish_at(published);

    let pass = sweeper.sweep_once(&mut HashSet::new()).await;

    world.sink.clear_fault();
    let refused = world.sink.refused();
    assert_eq!(
        refused.last().map(|event| event.payload.event_type()),
        Some("llm_response"),
        "the pass tried the kept event first, before the archive: {refused:?}"
    );
    assert!(pass.is_err(), "the bus's failure ends the pass: {pass:?}");
    assert_eq!(world.sink.events().len(), published, "nothing went out");
    assert_eq!(
        world
            .store
            .unpublished_llm_responses(&id)
            .await
            .unwrap()
            .len(),
        1,
        "the row keeps its copy"
    );

    assert_eq!(
        a_pass(&world, &sweeper).await,
        ["llm_response", "invocation_archived"],
        "the next pass: the kept event, then the archive"
    );
    assert_eq!(copies_of(&world, &kept), 1, "the kept event went out once");
    assert!(
        world
            .store
            .unpublished_llm_responses(&id)
            .await
            .unwrap()
            .is_empty(),
        "the row lets its copy go"
    );
    assert_counted_once(&world, cost_of(usage(BILLED.0, BILLED.1))).await;
}

/// A run that failed by itself: its agent turn's `llm.failure` went out,
/// then its own `failed`, which its row stores; the stop lost its archive.
/// The row keeps the call's `llm.failure` for good, as every failed agent
/// turn's does, and the run's own ending stands for its rows. The sweeper
/// publishes the archive alone, and the call's event is not published
/// again.
#[tokio::test]
async fn a_run_that_failed_by_itself_has_its_archive_published_alone() {
    let world = a_world().await;
    world.sink.fail_publish_at(THE_RUNS_ARCHIVE);
    let outcome = world.run_with(&an_empty_answer()).await;
    world.sink.clear_fault();
    let refused = world.sink.refused();
    assert_eq!(
        refused.first().map(|event| event.payload.event_type()),
        Some("invocation_archived"),
        "the stop fell at the run's archive, after its failed: {outcome:?}"
    );

    assert_eq!(
        a_pass(&world, &the_sweeper(&world)).await,
        ["invocation_archived"],
        "the sweeper publishes the archive alone"
    );
}

/// **Red before issue 1199.** The kept `llm.response` is larger than the
/// broker takes: the stop fell at its publish, before the broker could
/// refuse it. The drop is folded with nothing published first. The
/// sweeper's pass puts the response out as a resume would, without its
/// parts and with the call's cost, under the kept event's `event_id`
/// (issue 1017), then the run's archive. The run has ended, so it does not
/// end again on the refusal: no `failed` goes out. The row keeps the copy
/// without its parts, as every row of a withheld response does.
#[tokio::test]
async fn a_kept_response_too_large_for_the_broker_goes_out_without_its_parts() {
    const LIMIT: usize = 64 * 1024;
    let world = a_world().await;
    world.sink.set_max_payload(LIMIT);
    let llm = FixtureClient::new();
    llm.push_response(canned(&"s".repeat(2 * LIMIT), BILLED.0, BILLED.1));
    let kept = stopped_at_its_cost(&world, &llm, "llm_response").await;
    the_drop_is_folded(&world).await;

    assert_eq!(
        a_pass(&world, &the_sweeper(&world)).await,
        ["llm_response", "invocation_archived"],
        "the response without its parts, then the archive"
    );
    let events = world.sink.events();
    let out: Vec<&Event> = events
        .iter()
        .filter(|event| event.envelope.event_id == kept.envelope.event_id)
        .collect();
    let [out] = out[..] else {
        panic!("the kept response went out once: {out:?}");
    };
    let EventPayload::LlmResponse(response) = &out.payload else {
        unreachable!()
    };
    assert!(
        response.parts.is_empty() && response.parts_withheld.is_some(),
        "it goes out without its parts, saying so: {response:?}"
    );
    assert_counted_once(&world, cost_of(usage(BILLED.0, BILLED.1))).await;
    assert_eq!(
        world
            .store
            .unpublished_llm_responses(&world.invocation_id().to_string())
            .await
            .unwrap()
            .len(),
        1,
        "the row keeps its copy"
    );
}

/// How long a held call, or the test waiting on it, waits before it fails
/// the test rather than hanging it.
const DEADLINE: Duration = Duration::from_secs(20);

/// A model whose call waits until the test lets it answer, after `first`,
/// when there is one, answered at once.
struct HeldCall {
    first: std::sync::Mutex<Option<ChatResponse>>,
    entered: Notify,
    release: Notify,
}

impl HeldCall {
    fn new() -> Self {
        Self {
            first: std::sync::Mutex::new(None),
            entered: Notify::new(),
            release: Notify::new(),
        }
    }

    /// A model that answers `first` at once, and holds the call after it.
    fn after(first: ChatResponse) -> Self {
        Self {
            first: std::sync::Mutex::new(Some(first)),
            ..Self::new()
        }
    }

    /// Wait until the run is in the held call, failing the test past the
    /// deadline.
    async fn entered(&self) {
        tokio::time::timeout(DEADLINE, self.entered.notified())
            .await
            .expect("the run never reached its model call");
    }
}

#[async_trait::async_trait]
impl crate::llm::LlmClient for HeldCall {
    async fn chat(
        &self,
        _request: crate::llm::ChatRequest,
    ) -> Result<ChatResponse, crate::llm::LlmError> {
        if let Some(first) = self.first.lock().unwrap().take() {
            return Ok(first);
        }
        self.entered.notify_one();
        tokio::time::timeout(DEADLINE, self.release.notified())
            .await
            .expect("the test never released the held model call");
        Ok(canned("done", BILLED.0, BILLED.1))
    }
}

/// Put the run's first `llm.response` back on its call's row, by hand, as
/// though its row had not let it go: the rows then keep an event. Returns
/// that event.
async fn the_first_response_kept_again(world: &World) -> Event {
    let first = world
        .sink
        .events()
        .into_iter()
        .find(|event| matches!(event.payload, EventPayload::LlmResponse(_)))
        .expect("the first call's llm.response went out");
    let EventPayload::LlmResponse(response) = &first.payload else {
        unreachable!()
    };
    let db = world.worker_db().await;
    let kept = sqlx::query("UPDATE llm_dispatch SET response_event = ? WHERE request_id = ?")
        .bind(serde_json::to_string(&first).unwrap())
        .bind(response.call_id.to_string())
        .execute(&db)
        .await
        .unwrap()
        .rows_affected();
    db.close().await;
    assert_eq!(kept, 1, "the first call's row keeps its llm.response again");
    first
}

/// The drop's mark lands while the runner drives the run, in its second
/// model call, and the rows keep an event (the first call's `llm.response`,
/// put back on its row by hand). The runner says the run is driven and
/// publishes nothing, even what the rows keep: the call under way may yet
/// close its row keeping its event. Once the drive has ended (that call's
/// `llm.response` went out, and the run found its row finished), the
/// runner publishes what the rows keep, and the row is ready.
#[tokio::test]
async fn a_run_the_runner_is_driving_is_not_ready_to_hand_off() {
    let world = a_world().await;
    let model = HeldCall::after(tool_use(
        super::lost_failure::TOOL,
        "tc-0",
        json!({}),
        BILLED,
    ));
    let run = world.runner.run(
        &world.agent,
        &model,
        TriggerSource::Manual,
        None,
        json!("go"),
    );
    let during = async {
        model.entered().await;
        the_drop_is_folded(&world).await;
        let kept = the_first_response_kept_again(&world).await;
        let before = world.sink.events().len();
        let answer = world.runner.before_hand_off(world.invocation_id()).await;
        let published = world.sink.events().len() - before;
        model.release.notify_one();
        (answer, published, kept)
    };
    let (outcome, (answer, published, kept)) = tokio::join!(run, during);
    assert!(
        matches!(answer, Ok(HandOff::Driven)),
        "the run is driven: {answer:?}"
    );
    assert_eq!(
        published, 0,
        "nothing published while it is, though the rows keep an event"
    );
    assert!(
        matches!(outcome, Err(ExecutorError::FinishedElsewhere { .. })),
        "the run finds its row finished: {outcome:?}"
    );

    let before = world.sink.events().len();
    let answer = world.runner.before_hand_off(world.invocation_id()).await;
    assert!(
        matches!(answer, Ok(HandOff::Ready)),
        "ready once its drive has ended: {answer:?}"
    );
    let published: Vec<Event> = world.sink.events().split_off(before);
    let [out] = &published[..] else {
        panic!("what the rows keep goes out once the drive has ended: {published:?}");
    };
    assert_same_event(out, &kept, "the very event the row keeps");
}

/// A row still in flight is not the sweeper's: what it keeps is for a
/// resume, or for a drop the daemon holding it publishes. Nothing goes out,
/// and the row keeps its copy.
#[tokio::test]
async fn a_row_in_flight_publishes_nothing_before_a_hand_off() {
    let world = a_world().await;
    stopped_at_its_cost(&world, &the_outcome(), "llm_response").await;
    let before = world.sink.events().len();

    let answer = world.runner.before_hand_off(world.invocation_id()).await;

    assert!(matches!(answer, Ok(HandOff::Ready)), "{answer:?}");
    assert_eq!(world.sink.events().len(), before, "nothing published");
    assert_eq!(
        world
            .store
            .unpublished_llm_responses(&world.invocation_id().to_string())
            .await
            .unwrap()
            .len(),
        1,
        "the row keeps its copy"
    );
}

/// A finished row whose agent id no event can carry was written by hand.
/// The sweeper holds such a row before it asks; asked anyway, the runner
/// publishes nothing for it, and does not stand in the hand-off's way.
#[tokio::test]
async fn a_finished_row_naming_no_valid_agent_publishes_nothing() {
    let world = a_world().await;
    stopped_at_its_cost(&world, &the_outcome(), "llm_response").await;
    the_drop_is_folded(&world).await;
    let db = world.worker_db().await;
    sqlx::query("UPDATE invocation_state SET agent_id = 'not an agent id'")
        .execute(&db)
        .await
        .unwrap();
    db.close().await;
    let before = world.sink.events().len();

    let answer = world.runner.before_hand_off(world.invocation_id()).await;

    assert!(matches!(answer, Ok(HandOff::Ready)), "{answer:?}");
    assert_eq!(world.sink.events().len(), before, "nothing published");
}

/// **Red before the review of PR 1213.** A live drop lands while the run is
/// in a long model call: the drop's mark finishes the row, long past the
/// sweeper's warning threshold here, and every pass leaves the row for the
/// run's drive. No hand-off was tried and the control plane is fine, so no
/// pass says the hand-off is unacknowledged (the `warned` set holds each
/// row the sweeper said that of). Nor does the pass that hands the row off
/// once the drive has ended: the warning counts from when the row could
/// first be handed off, not from the drop's mark.
#[tokio::test]
async fn a_row_left_for_its_drive_is_not_reported_as_an_unacknowledged_hand_off() {
    let world = a_world().await;
    let model = HeldCall::new();
    let sweeper = the_sweeper(&world);
    let mut warned = HashSet::new();
    let id = || world.invocation_id().to_string();
    let run = world.runner.run(
        &world.agent,
        &model,
        TriggerSource::Manual,
        None,
        json!("go"),
    );
    let during = async {
        model.entered().await;
        the_drop_is_folded(&world).await;
        for _ in 0..2 {
            sweeper
                .sweep_once(&mut warned)
                .await
                .expect("a pass of the sweeper");
        }
        let row = world.store.get_invocation_state(&id()).await.unwrap();
        model.release.notify_one();
        row
    };
    let (outcome, row) = tokio::join!(run, during);
    assert!(
        warned.is_empty(),
        "no pass says the hand-off of a row left for its run's drive is \
         unacknowledged: {warned:?}"
    );
    assert!(
        row.is_some_and(|row| row.archive_status.is_none()),
        "the row is left for the run's drive, not handed off"
    );
    assert!(
        matches!(outcome, Err(ExecutorError::FinishedElsewhere { .. })),
        "the run finds its row finished: {outcome:?}"
    );

    assert_eq!(
        a_pass_noting(&world, &sweeper, &mut warned).await,
        ["invocation_archived"],
        "once the drive has ended, the row is handed off"
    );
    assert!(
        warned.is_empty(),
        "the hand-off just made is not called unacknowledged: {warned:?}"
    );
}

/// [`a_pass`], keeping the sweeper's record of the rows it warned of.
async fn a_pass_noting(
    world: &World,
    sweeper: &ArchiveRetrySweeper,
    warned: &mut HashSet<String>,
) -> Vec<&'static str> {
    let from = world.sink.events().len();
    sweeper
        .sweep_once(warned)
        .await
        .expect("a pass of the sweeper");
    world.sink.events()[from..]
        .iter()
        .map(|event| event.payload.event_type())
        .collect()
}
