//! A failed sampling call's `llm.failure` too large for the broker (issues
//! 1167 and 1202).
//!
//! A sampling or elicitation call's failure declines the server's request
//! and the run goes on, so its row keeps its `llm.failure` only until the
//! publish returns. A refusal of that publish for its size ends the run, as
//! any refused publish does (#828): the event without its error message
//! goes out first, and the row keeps it in the whole event's place, so a
//! resume after a stop before the run's end publishes it again and ends the
//! run on the same refusal.
//!
//! The run makes two billed calls: a turn that asks for the tool, and the
//! sampling call the tool's server asks for, which comes back empty and is
//! billed for its prompt.

use super::resume::stopped_before_the_runs_mark;
use super::*;

/// The turn that asks for the tool, tokens in and out.
const TURN: (u32, u32) = (10_000, 2_000);

/// The sampling call comes back empty and is billed for its prompt.
const SAMPLED_PROMPT: u32 = 2_500;

/// What the run was billed: the turn, then the sampling call, summed in the
/// order the run summed them.
fn spent() -> f64 {
    cost_of(usage(TURN.0, TURN.1)) + cost_of(usage(SAMPLED_PROMPT, 0))
}

/// The model: a turn that asks for the tool, then the sampling call's empty
/// answer.
fn sampling_model() -> FixtureClient {
    let llm = FixtureClient::new();
    llm.push_response(tool_use(TOOL, "tc-0", json!({}), TURN));
    llm.push_response(empty_answer(SAMPLED_PROMPT));
    llm
}

/// [`a_world`], with a tool whose first call samples once, run with its
/// server's requests.
async fn a_sampling_world(limit: Limit) -> (World, Arc<FailureBroker>) {
    let (world, broker) = a_world(limit).await;
    world.tool.sample_on(&[0]);
    (world, broker)
}

async fn run(world: &World) -> Result<InvocationOutcome, ExecutorError> {
    world
        .runner
        .run_with_server_requests(
            &world.agent,
            &sampling_model(),
            TriggerSource::Manual,
            None,
            json!("go"),
            Some(world.tool.sampling_channel()),
        )
        .await
}

/// The sampling call's whole `llm.failure` was a sampling call's.
fn assert_the_sampling_calls(whole: &Event) {
    let EventPayload::LlmFailure(failure) = &whole.payload else {
        unreachable!()
    };
    assert_eq!(
        failure.origin,
        crate::events::LlmCallOrigin::Sampling {
            server: SIM_SAMPLING_SERVER.to_string()
        },
        "the sampling call's"
    );
}

/// **Red before issue 1202.** The sampling call fails, billed, and the
/// broker refuses its `llm.failure` for its size. The event without its
/// error message goes out in its place, then the run ends on the refusal,
/// as before. Both calls are counted once.
#[tokio::test]
async fn a_sampling_failure_too_large_for_the_broker_goes_out_without_its_message() {
    let (world, broker) = a_sampling_world(Limit::UnderTheText).await;
    let outcome = run(&world).await;
    assert!(
        ends_on_the_refusal(&outcome),
        "the refusal ends the run: {outcome:?}"
    );
    let events = world.sink.events();
    assert_the_cost_reports_count_each_call_once(
        &world,
        &events,
        spent(),
        2,
        TURN.0 + SAMPLED_PROMPT,
    )
    .await;
    let whole = the_whole_failure(&broker);
    assert_the_sampling_calls(&whole);
    let copies = copies_in_its_place(&events, &whole, limit_under(&whole));
    let [in_its_place] = &copies[..] else {
        panic!("one copy: {copies:?}");
    };
    assert_eq!(
        kinds(&events[6..]),
        [
            "llm_request",
            "llm_dispatched",
            "llm_failure",
            "failed",
            "invocation_archived",
        ],
        "the sampling call's events, then the run's ending"
    );
    assert_the_run_ended_on_the_refusal(&events, &whole, in_its_place, spent());
}

/// **Red before issue 1202.** The same, and the daemon stops before the
/// run's mark, with the tool call the sampling call ran in left in flight.
/// The broker comes back with a limit the whole failure fits under. After
/// the operator's `fq invocation resume` records the tool's interrupted
/// result, the resume publishes the same event without its error message
/// again and ends the run on the refusal the row records, rather than go
/// on as after a declined request: the live run ended there.
#[tokio::test]
async fn a_resume_after_a_stop_ends_on_the_recorded_refusal_under_any_limit() {
    let (world, broker) = a_sampling_world(Limit::UnderTheText).await;
    stopped_before_the_runs_mark(&world, run(&world)).await;
    let whole = the_whole_failure(&broker);
    let invocation_id = world.invocation_id();

    broker.set(Limit::Raised);
    let refused = world
        .runner
        .resume(&world.agent, &FixtureClient::new(), invocation_id)
        .await;
    assert!(
        matches!(
            refused,
            Err(ExecutorError::Resume(ResumeError::AmbiguousWal { .. }))
        ),
        "the tool call is ambiguous, and the run waits for an operator: {refused:?}"
    );
    world
        .store
        .inject_interrupted_results(&invocation_id.to_string())
        .await
        .unwrap();
    let from = world.sink.events().len();
    let resumed = world
        .runner
        .resume(&world.agent, &FixtureClient::new(), invocation_id)
        .await;
    let events = world.sink.events();
    assert!(
        ends_on_the_refusal(&resumed),
        "the resume ends the run on the recorded refusal: {resumed:?}, {:?}",
        kinds(&events[from..])
    );
    assert_eq!(
        kinds(&events[from..]),
        ["llm_failure", "failed", "invocation_archived"],
        "the resume's events"
    );
    let copies = copies_in_its_place(&events, &whole, limit_under(&whole));
    assert_eq!(copies.len(), 2, "the same event without its message, again");
    assert_the_run_ended_on_the_refusal(&events, &whole, &copies[1], spent());
    assert_the_cost_reports_count_each_call_once(
        &world,
        &events,
        spent(),
        2,
        TURN.0 + SAMPLED_PROMPT,
    )
    .await;
}

/// **Red before issue 1202.** The same stop, dropped by the operator
/// instead, under a raised limit.
/// The drop publishes what the sampling call's row keeps, by the resume's
/// own code, and ends the run on the refusal it records; the drop carries
/// no totals, since the run's own `failed` does.
#[tokio::test]
async fn a_drop_ends_a_sampling_run_on_the_refusal_its_row_records() {
    let (world, broker) = a_sampling_world(Limit::UnderTheText).await;
    stopped_before_the_runs_mark(&world, run(&world)).await;
    let whole = the_whole_failure(&broker);
    let from = world.sink.events().len();

    broker.set(Limit::Raised);
    let totals = world
        .runner
        .before_drop(world.invocation_id())
        .await
        .expect("the drop may go out");
    assert!(
        totals.is_none(),
        "the run's own failed carries its totals: {totals:?}"
    );
    let events = world.sink.events();
    assert_eq!(
        kinds(&events[from..]),
        ["llm_failure", "failed", "invocation_archived"],
        "what goes out before the drop"
    );
    let copies = copies_in_its_place(&events, &whole, limit_under(&whole));
    assert_the_run_ended_on_the_refusal(&events, &whole, &copies[1], spent());
    assert_the_cost_reports_count_each_call_once(
        &world,
        &events,
        spent(),
        2,
        TURN.0 + SAMPLED_PROMPT,
    )
    .await;
}
