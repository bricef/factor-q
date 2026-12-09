//! What a resume does with a failed agent turn whose `llm.failure` went out
//! without its error message, under any limit the broker comes back with
//! (issue 1202).
//!
//! A failed agent turn's row keeps its `llm.failure` for good (issue 1108),
//! and a resume that finds the run in flight reproduces the failure, that
//! event first. Once the broker has refused the whole event, the row keeps
//! the event without its error message in its place, which records the
//! refusal: a resume ends the run on that refusal, as the live run did,
//! whatever limit the broker has by then.

use super::*;

/// Stop `run`, a run of `world`'s, after its failure went out without its
/// error message and before its row is marked finished: the write of the
/// mark fails, as it does when the daemon stops first, and the run is left
/// in flight.
pub(super) async fn stopped_before_the_runs_mark(
    world: &World,
    run: impl std::future::Future<Output = Result<InvocationOutcome, ExecutorError>>,
) {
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
    let outcome = run.await;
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

/// **Red before issue 1202.** The failure went out without its error
/// message, then the daemon stopped before the run's mark. The next start
/// publishes the same event again, the same `event_id`, and ends the run on
/// the same refusal. The projection keeps one row for the two copies, and
/// the cost reports count the call once.
#[tokio::test]
async fn a_stop_before_the_runs_mark_ends_the_resume_on_the_same_refusal() {
    let (world, broker) = a_world(Limit::UnderTheText).await;
    stopped_before_the_runs_mark(&world, world.run_with(&model())).await;
    let whole = the_whole_failure(&broker);
    let from = world.sink.events().len();

    let resumed = world
        .runner
        .resume(&world.agent, &FixtureClient::new(), world.invocation_id())
        .await;
    assert!(
        ends_on_the_refusal(&resumed),
        "the resume ends the run on the same refusal: {resumed:?}"
    );
    let events = world.sink.events();
    assert_eq!(
        kinds(&events[from..]),
        ["llm_failure", "failed", "invocation_archived"],
        "the resume's events"
    );
    let copies = copies_in_its_place(&events, &whole, limit_under(&whole));
    assert_eq!(copies.len(), 2, "the resume's copy is the second");
    assert_the_run_ended_on_the_refusal(&events, &whole, &copies[1], billed());
    assert_the_cost_reports_count_each_call_once(&world, &events, billed(), 1, PROMPT).await;
    if let Err(violations) = crate::test_support::oracle::check_resume_trace(&events[from..]) {
        panic!("the resume's trace: {violations:?}");
    }
}

/// **Red before issue 1202.** The same stop, and the broker comes back with
/// a limit the whole failure fits under. The resume still ends the run on
/// the refusal the live run met, publishing the same event without its
/// error message again, rather than reproduce the failure as a provider
/// error whose text the stream already says is not on the record.
#[tokio::test]
async fn a_resume_under_a_raised_limit_still_ends_on_the_refusal() {
    let (world, broker) = a_world(Limit::UnderTheText).await;
    stopped_before_the_runs_mark(&world, world.run_with(&model())).await;
    let whole = the_whole_failure(&broker);
    let from = world.sink.events().len();

    broker.set(Limit::Raised);
    let resumed = world
        .runner
        .resume(&world.agent, &FixtureClient::new(), world.invocation_id())
        .await;
    let events = world.sink.events();
    assert!(
        ends_on_the_refusal(&resumed),
        "the resume ends the run on the refusal, under any limit: {resumed:?}, {:?}",
        kinds(&events[from..])
    );
    assert_eq!(
        kinds(&events[from..]),
        ["llm_failure", "failed", "invocation_archived"],
        "the resume's events"
    );
    let copies = copies_in_its_place(&events, &whole, limit_under(&whole));
    assert_eq!(copies.len(), 2, "the same event without its message, again");
    assert_the_run_ended_on_the_refusal(&events, &whole, &copies[1], billed());
    assert_the_cost_reports_count_each_call_once(&world, &events, billed(), 1, PROMPT).await;
}

/// The same stop, and the broker comes back refusing the event without its
/// error message too. The resume ends the run on the refusal of the whole
/// failure, rather than return the new refusal and leave the run in flight
/// for every start to refuse again (#828). A guard: before issue 1202 the
/// resume measured the whole event and ended the run the same way.
#[tokio::test]
async fn a_resume_refused_its_publish_without_the_message_still_ends_the_run() {
    let (world, broker) = a_world(Limit::UnderTheText).await;
    stopped_before_the_runs_mark(&world, world.run_with(&model())).await;
    let whole = the_whole_failure(&broker);
    let from = world.sink.events().len();

    broker.set(Limit::UnderEveryFailure);
    let resumed = world
        .runner
        .resume(&world.agent, &FixtureClient::new(), world.invocation_id())
        .await;
    assert!(
        ends_on_the_refusal(&resumed),
        "the resume ends the run: {resumed:?}"
    );
    let events = world.sink.events();
    assert_eq!(
        kinds(&events[from..]),
        ["failed", "invocation_archived"],
        "the resume's events"
    );
    the_refusals_failed(&events[from..], &whole, limit_under(&whole), billed());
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

/// **Red before issue 1202.** The resume's own publish of the event without
/// its error message fails: the broker is still away. The resume returns that error and leaves the
/// run in flight, its row still keeping its copy, rather than end the run
/// with the call's cost on no event. The next start publishes it and ends
/// the run on the refusal.
#[tokio::test]
async fn a_fault_at_the_resumes_publish_leaves_the_run_in_flight_with_its_copy() {
    let (world, broker) = a_world(Limit::UnderTheText).await;
    stopped_before_the_runs_mark(&world, world.run_with(&model())).await;
    let whole = the_whole_failure(&broker);
    let invocation_id = world.invocation_id();

    world.sink.fail_publish_at(world.sink.events().len());
    let faulted = world
        .runner
        .resume(&world.agent, &FixtureClient::new(), invocation_id)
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

    world.sink.clear_fault();
    let from = world.sink.events().len();
    let resumed = world
        .runner
        .resume(&world.agent, &FixtureClient::new(), invocation_id)
        .await;
    assert!(
        ends_on_the_refusal(&resumed),
        "the next start ends the run: {resumed:?}"
    );
    let events = world.sink.events();
    assert_eq!(
        kinds(&events[from..]),
        ["llm_failure", "failed", "invocation_archived"],
        "the next start's events"
    );
    let copies = copies_in_its_place(&events, &whole, limit_under(&whole));
    assert_eq!(
        copies.len(),
        2,
        "the live run's copy, then the next start's"
    );
    assert_the_cost_reports_count_each_call_once(&world, &events, billed(), 1, PROMPT).await;
}

/// **Red before issue 1202.** The whole `llm.failure` reached the stream,
/// under a broker that took it, and the acknowledgement was lost. The
/// broker then comes back with a limit the whole event is over, and the
/// resume finds the kept failure too large: what it publishes in its place
/// has the whole event's `event_id`, so the projection keeps one row for
/// the two, and the cost reports count the call once. One published under
/// an `event_id` of its own would count it twice.
#[tokio::test]
async fn a_resume_under_a_lower_limit_counts_a_failure_that_went_out_whole_once() {
    let (world, broker) = a_world(Limit::Raised).await;
    world.sink.lose_ack_at(IN_ITS_PLACE);
    let outcome = world.run_with(&model()).await;
    assert!(
        matches!(outcome, Err(ExecutorError::Bus(BusError::Publish(_)))),
        "the stop: {outcome:?}"
    );
    let whole = world.sink.events()[IN_ITS_PLACE].clone();
    assert_eq!(
        whole.payload.event_type(),
        "llm_failure",
        "the whole failure went out"
    );

    world.sink.clear_fault();
    broker.set(Limit::UnderTheText);
    let from = world.sink.events().len();
    let resumed = world
        .runner
        .resume(&world.agent, &FixtureClient::new(), world.invocation_id())
        .await;
    assert!(
        ends_on_the_refusal(&resumed),
        "the resume ends the run on the refusal: {resumed:?}"
    );
    let events = world.sink.events();
    assert_eq!(
        kinds(&events[from..]),
        ["llm_failure", "failed", "invocation_archived"],
        "the resume's events"
    );
    for copy in &events[IN_ITS_PLACE..] {
        if let EventPayload::LlmFailure(_) = copy.payload {
            assert_eq!(
                copy.envelope.event_id, whole.envelope.event_id,
                "every llm.failure of the call on the stream has the one event_id"
            );
        }
    }
    assert_the_cost_reports_count_each_call_once(&world, &events, billed(), 1, PROMPT).await;
}

/// The row keeps the failure without its error message before that event
/// goes out. Here the write that keeps it fails, as it does when the daemon
/// stops first: nothing goes out in the whole event's place, the row still
/// keeps the whole failure, and the run is left in flight, with nothing on
/// the stream saying the message was withheld. So a resume under a broker
/// that now takes the whole event publishes it whole and reproduces the
/// failure, which ends the run on its `failed`, as a failed agent turn
/// ends it. Had the event without its message gone out before the write,
/// the stream would hold it and then the whole event, and the run's ending
/// would contradict the refusal the stream recorded (the review of PR
/// 1214).
#[tokio::test]
async fn a_stop_at_the_rows_keep_publishes_nothing_in_the_failures_place() {
    let (world, broker) = a_world(Limit::UnderTheText).await;
    let db = world.worker_db().await;
    sqlx::query(
        "CREATE TRIGGER the_daemon_stops \
         BEFORE UPDATE OF failure_event ON llm_dispatch \
         WHEN OLD.failure_event IS NOT NULL AND NEW.failure_event IS NOT NULL \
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
        "the stop at the row's keep: {outcome:?}"
    );
    let events = world.sink.events();
    assert_eq!(
        kinds(&events),
        ["triggered", "llm_request", "llm_dispatched"],
        "nothing went out in the whole failure's place"
    );
    let whole = the_whole_failure(&broker);
    let invocation_id = world.invocation_id().to_string();
    let rows = world
        .store
        .list_llm_dispatches_for_invocation(&invocation_id)
        .await
        .unwrap();
    let [row] = &rows[..] else {
        panic!("one call: {rows:?}");
    };
    let kept = world
        .store
        .llm_failure_event(&invocation_id, &row.request_id)
        .await
        .unwrap()
        .expect("the row keeps a copy");
    assert_same_event(
        &Event::from_wire(kept.as_bytes()).unwrap(),
        &whole,
        "the row still keeps the whole failure",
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

    broker.set(Limit::Raised);
    let from = events.len();
    let resumed = world
        .runner
        .resume(&world.agent, &FixtureClient::new(), world.invocation_id())
        .await;
    assert!(
        matches!(resumed, Err(ExecutorError::Llm(_))),
        "the resume reproduces the failure, which ends the run: {resumed:?}"
    );
    let events = world.sink.events();
    assert_eq!(
        kinds(&events[from..]),
        ["llm_failure", "failed", "invocation_archived"],
        "the resume's events"
    );
    assert_same_event(
        &events[from],
        &whole,
        "the whole failure goes out, as nothing on the stream said otherwise",
    );
    assert_the_cost_reports_count_each_call_once(&world, &events, billed(), 1, PROMPT).await;
}
