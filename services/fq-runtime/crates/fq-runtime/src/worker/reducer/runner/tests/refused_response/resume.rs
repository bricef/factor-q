//! What a resume does with a run whose response went out without its parts,
//! and what happens when that event cannot go out either (issue 1017).
//!
//! The live run that published the event without its parts has decided the
//! call's outcome on the stream: a resume must end the run on the same
//! refusal, whatever limit the broker has come back with, never go on with
//! the answer the stream never held. A fault at the resume's own publish of
//! it leaves the run in flight, with its copy kept, for the next start. And
//! a broker that refuses even the event without its parts still sees the
//! run end, on the whole event's refusal, live or on resume.

use std::sync::atomic::{AtomicBool, Ordering};

use super::super::lost_failure::TOOL;
use super::*;
use crate::bus::EventSink;
use crate::test_support::sim::{RecordingSink, ScriptedTool};
use fq_tools::ToolResult;

/// Stop the run after its response went out without its parts and before
/// its row is marked finished: the write of the mark fails, as it does when
/// the daemon stops first, and the run is left in flight.
pub(super) async fn stopped_before_the_runs_mark(world: &World) {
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
    assert!(
        matches!(outcome, Err(ExecutorError::WorkerStore(_))),
        "the stop: {outcome:?}"
    );
}

/// `outcome`, cut short for a failure message: a completed run's outcome
/// carries the whole answer, a hundred kilobytes here.
fn short(outcome: &Result<InvocationOutcome, ExecutorError>) -> String {
    format!("{outcome:?}").chars().take(160).collect()
}

fn ends_on_the_refusal(outcome: &Result<InvocationOutcome, ExecutorError>) -> bool {
    matches!(
        outcome,
        Err(ExecutorError::InvocationFailed {
            kind: crate::events::FailureKind::PayloadTooLarge,
            ..
        })
    )
}

/// The refusal's `failed` names the whole `llm.response`, at its whole
/// size and the limit it passed live: not the size of anything published
/// after it.
fn assert_the_failed_names_the_whole_response(events: &[Event], whole: &Event) {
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
    assert_eq!(
        payload.detail,
        Some(crate::events::FailureDetail::PayloadTooLarge {
            event_type: crate::events::EventKind::LlmResponse,
            size_bytes: wire_size(whole),
            limit_bytes: LIMIT as u64,
        }),
        "the detail names the whole llm.response"
    );
}

/// **Red before the review of PR 1201.** The response went out without its
/// parts, then the daemon stopped before the run's mark, and the broker
/// came back with a limit the whole response fits under. The resume still
/// ends the run on the refusal the live run met, publishing the same event
/// without its parts again: the stream already says the answer is not on
/// the record, and a resume that published the whole one and went on to
/// `completed` would contradict it.
#[tokio::test]
async fn a_resume_under_a_raised_limit_still_ends_on_the_refusal() {
    let world = a_limited_world().await;
    stopped_before_the_runs_mark(&world).await;
    let whole = the_whole_response(&world);
    let from = world.sink.events().len();

    world.sink.set_max_payload(16 * 1024 * 1024);
    let resumed = world
        .runner
        .resume(&world.agent, &model(), world.invocation_id())
        .await;
    let events = world.sink.events();
    assert!(
        ends_on_the_refusal(&resumed),
        "the resume ends the run on the refusal, under any limit: {}, {:?}",
        short(&resumed),
        kinds(&events[from..])
    );
    assert_eq!(
        kinds(&events[from..]),
        ["llm_response", "failed", "invocation_archived"],
        "the resume's events"
    );
    let copies = copies_in_its_place(&events, &whole, LIMIT);
    assert_eq!(copies.len(), 2, "the same event without its parts, again");
    assert_the_run_ended_on_the_refusal(&events, &whole, &copies[1]);
    assert_the_cost_reports_count_the_call_once(&world, &events).await;
}

/// The resume's own publish of the event without its parts fails: the
/// broker is still away. The resume returns that error and leaves the run
/// in flight, its row still keeping its copy, rather than end the run with
/// the call's cost on no event. The next start publishes it and ends the
/// run on the refusal.
#[tokio::test]
async fn a_fault_at_the_resumes_publish_leaves_the_run_in_flight_with_its_copy() {
    let world = a_limited_world().await;
    stopped_before_the_runs_mark(&world).await;
    let whole = the_whole_response(&world);
    let invocation_id = world.invocation_id();

    world.sink.fail_publish_at(world.sink.events().len());
    let faulted = world
        .runner
        .resume(&world.agent, &model(), invocation_id)
        .await;
    assert!(
        matches!(faulted, Err(ExecutorError::Bus(BusError::Publish(_)))),
        "the fault: {faulted:?}"
    );
    assert_eq!(
        world
            .store
            .find_in_flight_invocations()
            .await
            .unwrap()
            .len(),
        1,
        "the run is left in flight"
    );
    let kept = world
        .store
        .unpublished_llm_responses(&invocation_id.to_string())
        .await
        .unwrap();
    let [(_, stored)] = &kept[..] else {
        panic!("the row still keeps its copy: {kept:?}");
    };
    assert_eq!(
        Event::from_wire(stored.as_bytes())
            .unwrap()
            .envelope
            .event_id,
        whole.envelope.event_id,
        "the copy is the call's llm.response"
    );

    world.sink.clear_fault();
    let from = world.sink.events().len();
    let resumed = world
        .runner
        .resume(&world.agent, &model(), invocation_id)
        .await;
    assert!(
        ends_on_the_refusal(&resumed),
        "the next start ends the run: {}",
        short(&resumed)
    );
    let events = world.sink.events();
    assert_eq!(
        kinds(&events[from..]),
        ["llm_response", "failed", "invocation_archived"],
        "the next start's events"
    );
    assert_the_cost_reports_count_the_call_once(&world, &events).await;
}

/// The row keeps the response without its parts before that event goes
/// out. Here the write that keeps it fails, as it does when the daemon
/// stops first: nothing goes out in the whole response's place, the row
/// still keeps the whole response, and the run is left in flight, with
/// nothing on the stream saying the parts were withheld. So a resume under
/// a broker that now takes the whole event publishes it whole and goes on
/// with the answer, here to completion. Had the event without its parts
/// gone out before the write, the stream would say the answer is not on
/// the record and then hold it, and the run would go on past the refusal
/// the stream recorded (the review of PR 1214).
#[tokio::test]
async fn a_stop_at_the_rows_keep_publishes_nothing_in_the_responses_place() {
    let world = a_limited_world().await;
    let db = world.worker_db().await;
    sqlx::query(
        "CREATE TRIGGER the_daemon_stops \
         BEFORE UPDATE OF response_event ON llm_dispatch \
         WHEN OLD.response_event IS NOT NULL AND NEW.response_event IS NOT NULL \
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
    assert!(
        matches!(outcome, Err(ExecutorError::WorkerStore(_))),
        "the stop at the row's keep: {}",
        short(&outcome)
    );
    let events = world.sink.events();
    assert_eq!(
        kinds(&events),
        ["triggered", "llm_request", "llm_dispatched"],
        "nothing went out in the whole response's place"
    );
    let whole = the_whole_response(&world);
    let invocation_id = world.invocation_id();
    let kept = world
        .store
        .unpublished_llm_responses(&invocation_id.to_string())
        .await
        .unwrap();
    let [(_, stored)] = &kept[..] else {
        panic!("the row keeps a copy: {}", kept.len());
    };
    assert_same_event(
        &Event::from_wire(stored.as_bytes()).unwrap(),
        &whole,
        "the row still keeps the whole response",
    );
    assert_eq!(
        world
            .store
            .find_in_flight_invocations()
            .await
            .unwrap()
            .len(),
        1,
        "the run is left in flight"
    );

    world.sink.set_max_payload(16 * 1024 * 1024);
    let from = events.len();
    let resumed = world
        .runner
        .resume(&world.agent, &FixtureClient::new(), invocation_id)
        .await;
    assert!(
        matches!(resumed, Ok(InvocationOutcome::Completed { .. })),
        "the resume goes on with the answer: {}",
        short(&resumed)
    );
    let events = world.sink.events();
    assert_eq!(
        events[from].payload.event_type(),
        "llm_response",
        "the resume opens on the call's response: {:?}",
        kinds(&events[from..])
    );
    assert_same_event(
        &events[from],
        &whole,
        "the whole response goes out, as nothing on the stream said otherwise",
    );
    assert_the_cost_reports_count_the_call_once(&world, &events).await;
}

/// A broker that refuses an `llm.response` without its parts for its size,
/// once armed, as one with a limit of a few hundred bytes would, and hands
/// everything else to the recording sink, whose own limit applies.
struct RefusesWithoutParts {
    inner: Arc<RecordingSink>,
    armed: AtomicBool,
}

impl RefusesWithoutParts {
    fn refuses(&self, event: &Event) -> bool {
        self.armed.load(Ordering::SeqCst)
            && matches!(
                &event.payload,
                EventPayload::LlmResponse(response) if response.parts_withheld.is_some()
            )
    }
}

#[async_trait::async_trait]
impl EventSink for RefusesWithoutParts {
    async fn publish(&self, event: &Event) -> Result<u64, BusError> {
        // The recording sink measures, records and refuses everything else
        // itself, so the whole response it refuses is in its `refused()`.
        if self.refuses(event) {
            let body_len = serde_json::to_vec(event).unwrap().len();
            self.check_size(event, body_len)?;
        }
        self.inner.publish(event).await
    }

    fn check_size(&self, event: &Event, body_len: usize) -> Result<(), BusError> {
        if self.refuses(event) {
            return Err(BusError::PayloadTooLarge {
                event_type: crate::events::EventKind::LlmResponse,
                size: body_len,
                limit: body_len - 1,
            });
        }
        self.inner.check_size(event, body_len)
    }
}

/// [`a_limited_world`], publishing through a [`RefusesWithoutParts`] armed
/// as `armed` says.
async fn a_world_refusing_without_parts(armed: bool) -> (World, Arc<RefusesWithoutParts>) {
    let dir = tempdir().unwrap();
    let store = Arc::new(
        WorkerStore::open(&dir.path().join("worker.db"))
            .await
            .unwrap(),
    );
    let recording = Arc::new(RecordingSink::new());
    recording.set_max_payload(LIMIT);
    let sink = Arc::new(RefusesWithoutParts {
        inner: recording.clone(),
        armed: AtomicBool::new(armed),
    });
    let tool = Arc::new(ScriptedTool::new(TOOL));
    tool.push_output(ToolResult::ok("the tool ran"));
    let mut tools = ToolRegistry::new();
    tools.register_fixture(tool.clone());
    let runner = ReducerRunner::new(
        Arc::new(ReducerContext::builder().tools(Arc::new(tools)).build()),
        Arc::new(
            RunnerConfig::builder()
                .event_sink(sink.clone() as Arc<dyn EventSink>)
                .pricing(test_pricing())
                .store(store.clone())
                .worker_id(test_worker_id())
                .build(),
        ),
        Harness::new(),
    );
    let agent = Agent::builder()
        .id(unique_agent_id("refused-response"))
        .model("claude-haiku")
        .system_prompt("be brief")
        .tools([TOOL])
        .budget(1.0)
        .build()
        .unwrap();
    let world = World {
        runner,
        store,
        sink: recording,
        agent,
        tool,
        dir,
    };
    (world, sink)
}

/// **Red before the review of PR 1201.** The broker refuses the response
/// without its parts too. The run still ends on the refusal of the whole
/// response, whose `failed` gives the whole response's size, not that of
/// the event refused after it; the call's cost is then in that `failed`
/// alone.
#[tokio::test]
async fn a_response_refused_without_its_parts_too_ends_on_the_whole_refusal() {
    let (world, _sink) = a_world_refusing_without_parts(true).await;
    let outcome = world.run_with(&model()).await;
    assert!(
        ends_on_the_refusal(&outcome),
        "the run ends: {}",
        short(&outcome)
    );
    let events = world.sink.events();
    assert_eq!(
        kinds(&events),
        [
            "triggered",
            "llm_request",
            "llm_dispatched",
            "failed",
            "invocation_archived",
        ],
        "the run's events"
    );
    assert_the_failed_names_the_whole_response(&events, &the_whole_response(&world));
}

/// **Red before the review of PR 1201.** The response went out without its
/// parts, the daemon stopped before the run's mark, and the broker came
/// back refusing that event too. The resume ends the run on the refusal of
/// the whole response, rather than return the new refusal and leave the
/// run in flight for every start to refuse again (#828).
#[tokio::test]
async fn a_resume_refused_its_publish_without_parts_still_ends_the_run() {
    let (world, sink) = a_world_refusing_without_parts(false).await;
    stopped_before_the_runs_mark(&world).await;
    let whole = the_whole_response(&world);
    let from = world.sink.events().len();

    sink.armed.store(true, Ordering::SeqCst);
    let resumed = world
        .runner
        .resume(&world.agent, &model(), world.invocation_id())
        .await;
    assert!(
        ends_on_the_refusal(&resumed),
        "the resume ends the run: {}",
        short(&resumed)
    );
    let events = world.sink.events();
    assert_eq!(
        kinds(&events[from..]),
        ["failed", "invocation_archived"],
        "the resume's events"
    );
    assert_the_failed_names_the_whole_response(&events[from..], &whole);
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
