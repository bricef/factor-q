//! A failed model call's `llm.failure` too large for the broker (issue
//! 1202).
//!
//! A failed call's `llm.failure` is the only event that carries what the
//! call cost. When the broker refuses it for its size, as a provider's long
//! error text can make it, the run ends on a `payload_too_large` `failed`
//! (#828), whose totals hold the call's cost; but no cost report reads a
//! `failed`. They sum the calls' own events (`projection/store/costs.rs`),
//! so `fq costs` missed a call that was made and paid for.
//!
//! The run now publishes, in the refused event's place, the very event less
//! its error message, saying so, and then ends as before, as a refused
//! `llm.response` does (issue 1017). These tests hold the call's cost to the
//! stream and the cost reports, once: live, after a stop at what goes out in
//! its place, on a resume under a raised or a lowered limit, and on a drop.
//!
//! The only failure that bills today is an empty answer, whose error message
//! is a short one of the runner's own. So the broker here is a double, a
//! [`FailureBroker`], whose limit the error text puts the call's
//! `llm.failure` over: it refuses one that carries its text, the whole
//! event, at the event's own size, and takes one without. The provider's
//! long error text, which does not bill, is run against the recording sink's
//! own limit in `real_size`. The recording sink behind the double keeps
//! every copy it is given, as the stream does once the broker's duplicate
//! window has passed.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, Ordering};

use super::lost_failure::{TOOL, World, assert_same_event, cost_of, usage};
use super::*;
use crate::bus::{BusError, EventSink};
use crate::control_plane::projection::store::ProjectionStore;
use crate::control_plane::store::ControlPlaneStore;
use crate::db::RuntimeDbPaths;
use crate::events::EventKind;
use crate::test_support::oracle::assert_valid_trace;
use crate::test_support::sim::{RecordingSink, SIM_SAMPLING_SERVER, ScriptedTool};
use crate::views::Views;
use fq_tools::ToolResult;

/// What the failing call is billed for: its prompt, for an empty answer.
const PROMPT: u32 = 3_000;

/// The publishes before the call's outcome: `triggered`, `llm.request`
/// and `llm.dispatched`. The broker refuses the call's whole `llm.failure`,
/// which the recording sink never sees, so the publish numbered 3 is what
/// goes out in its place.
const IN_ITS_PLACE: usize = 3;

/// What the failing call was billed.
pub(super) fn billed() -> f64 {
    cost_of(usage(PROMPT, 0))
}

/// An empty answer, billed for its prompt: the call fails with
/// `empty_response`, its usage and cost recovered.
pub(super) fn empty_answer(prompt: u32) -> ChatResponse {
    ChatResponse {
        parts: vec![],
        stop_reason: StopReason::EndTurn,
        usage: usage(prompt, 0),
        reported_cost_usd: None,
    }
}

/// A model whose one answer is empty: the run's one call fails, billed.
pub(super) fn model() -> FixtureClient {
    let llm = FixtureClient::new();
    llm.push_response(empty_answer(PROMPT));
    llm
}

/// What [`FailureBroker`] takes of a call's `llm.failure`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Limit {
    /// Every one: a limit the whole event fits under.
    Raised = 0,
    /// One without its error text, and not one with it, the whole event.
    UnderTheText = 1,
    /// None: a limit even the event without its error text is over.
    UnderEveryFailure = 2,
}

/// A broker whose limit only a call's `llm.failure` can meet, as [`Limit`]
/// says. A refused one is refused at its own size on the wire, against a
/// limit one byte under it, and is kept in [`Self::refused`]. Everything else
/// goes to the recording sink, whose own limit applies.
pub(super) struct FailureBroker {
    inner: Arc<RecordingSink>,
    limit: AtomicU8,
    refused: Mutex<Vec<Event>>,
}

impl FailureBroker {
    /// The broker comes back with `limit`.
    pub(super) fn set(&self, limit: Limit) {
        self.limit.store(limit as u8, Ordering::SeqCst);
    }

    /// Every `llm.failure` it refused, in order.
    pub(super) fn refused(&self) -> Vec<Event> {
        self.refused.lock().unwrap().clone()
    }

    fn refuses(&self, event: &Event) -> bool {
        let EventPayload::LlmFailure(failure) = &event.payload else {
            return false;
        };
        match self.limit.load(Ordering::SeqCst) {
            limit if limit == Limit::UnderTheText as u8 => !failure.error_message.is_empty(),
            limit => limit == Limit::UnderEveryFailure as u8,
        }
    }
}

#[async_trait::async_trait]
impl EventSink for FailureBroker {
    async fn publish(&self, event: &Event) -> Result<u64, BusError> {
        let body_len = serde_json::to_vec(event).unwrap().len();
        if self.refuses(event) {
            self.refused.lock().unwrap().push(event.clone());
            return Err(self.check_size(event, body_len).unwrap_err());
        }
        self.inner.publish(event).await
    }

    fn check_size(&self, event: &Event, body_len: usize) -> Result<(), BusError> {
        if self.refuses(event) {
            let size = crate::bus::size::wire_len(event, body_len);
            return Err(BusError::PayloadTooLarge {
                event_type: EventKind::LlmFailure,
                size,
                limit: size - 1,
            });
        }
        self.inner.check_size(event, body_len)
    }
}

/// The harness of the lost failure, publishing through a [`FailureBroker`]
/// at `limit`, with an agent granted sampling from the tool's server.
pub(super) async fn a_world(limit: Limit) -> (World, Arc<FailureBroker>) {
    let dir = tempdir().unwrap();
    let store = Arc::new(
        WorkerStore::open(&dir.path().join("worker.db"))
            .await
            .unwrap(),
    );
    let recording = Arc::new(RecordingSink::new());
    let broker = Arc::new(FailureBroker {
        inner: recording.clone(),
        limit: AtomicU8::new(limit as u8),
        refused: Mutex::default(),
    });
    let tool = Arc::new(ScriptedTool::new(TOOL));
    tool.push_output(ToolResult::ok("the tool ran"));
    let mut tools = ToolRegistry::new();
    tools.register_fixture(tool.clone());
    let runner = ReducerRunner::new(
        Arc::new(ReducerContext::builder().tools(Arc::new(tools)).build()),
        Arc::new(
            RunnerConfig::builder()
                .event_sink(broker.clone() as Arc<dyn EventSink>)
                .pricing(test_pricing())
                .store(store.clone())
                .worker_id(test_worker_id())
                .build(),
        ),
        Harness::new(),
    );
    let agent = Agent::builder()
        .id(unique_agent_id("refused-failure"))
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
    let world = World {
        runner,
        store,
        sink: recording,
        agent,
        tool,
        dir,
    };
    (world, broker)
}

pub(super) fn kinds(events: &[Event]) -> Vec<&str> {
    events
        .iter()
        .map(|event| event.payload.event_type())
        .collect()
}

/// The size the broker measured `event` at: its JSON and the header the
/// bus sends with it.
pub(super) fn wire_size(event: &Event) -> u64 {
    let body = serde_json::to_vec(event).unwrap();
    crate::bus::size::wire_len(event, body.len()) as u64
}

/// The call's whole `llm.failure`, the first one the broker refused.
pub(super) fn the_whole_failure(broker: &FailureBroker) -> Event {
    let refused = broker.refused();
    let whole = refused.first().expect("the broker refused an llm.failure");
    let EventPayload::LlmFailure(failure) = &whole.payload else {
        unreachable!()
    };
    assert!(
        !failure.error_message.is_empty(),
        "the first refused is the whole event, with its error message"
    );
    whole.clone()
}

/// Every copy on the stream of what went out in place of `whole`, the
/// call's `llm.failure` the broker refused at `limit`. Each is the one
/// event: `whole` less its error message, saying how large `whole` was and
/// the limit it passed, with everything else `whole` carries, its
/// `event_id`, parent, usage and cost included. Fails when there is none.
pub(super) fn copies_in_its_place(events: &[Event], whole: &Event, limit: u64) -> Vec<Event> {
    let EventPayload::LlmFailure(failure) = &whole.payload else {
        panic!(
            "the refused event is the call's llm.failure: {}",
            whole.payload.event_type()
        );
    };
    let copies: Vec<Event> = events
        .iter()
        .filter(|event| {
            matches!(&event.payload, EventPayload::LlmFailure(f) if f.call_id == failure.call_id)
        })
        .cloned()
        .collect();
    let Some(first) = copies.first() else {
        panic!(
            "the call's usage and cost are on the stream, in its llm.failure without its \
             error message: {:?}",
            kinds(events)
        );
    };
    for copy in &copies[1..] {
        assert_same_event(copy, first, "every copy on the stream is the one event");
    }
    let mut expected = serde_json::to_value(whole).unwrap();
    expected["payload"]["payload"]["error_message"] = json!("");
    expected["payload"]["payload"]["error_message_withheld"] = json!({
        "size_bytes": wire_size(whole),
        "limit_bytes": limit,
    });
    assert_eq!(
        serde_json::to_value(first).unwrap(),
        expected,
        "the refused llm.failure, less its error message, saying why"
    );
    copies
}

/// What [`FailureBroker`] refused `whole` at: one byte under its size.
pub(super) fn limit_under(whole: &Event) -> u64 {
    wire_size(whole) - 1
}

/// The one `failed` on `events`: the refusal's, naming the call's
/// `llm.failure` at its whole size and `limit`, the limit it passed, and
/// carrying `spent`, the run's cost, in its totals. Returns it.
pub(super) fn the_refusals_failed<'a>(
    events: &'a [Event],
    whole: &Event,
    limit: u64,
    spent: f64,
) -> &'a Event {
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
            event_type: EventKind::LlmFailure,
            size_bytes: wire_size(whole),
            limit_bytes: limit,
        }),
        "the detail names the whole llm.failure"
    );
    let totals = payload.partial_totals;
    assert!(
        (totals.total_cost - spent).abs() < 1e-12,
        "the run's cost, {spent}, is on its failed: {totals:?}"
    );
    failed
}

/// The run ended on the refusal: its `failed` is the refusal's, chained on
/// from `in_its_place`, what went out in the whole event's place.
pub(super) fn assert_the_run_ended_on_the_refusal(
    events: &[Event],
    whole: &Event,
    in_its_place: &Event,
    spent: f64,
) {
    let failed = the_refusals_failed(events, whole, limit_under(whole), spent);
    assert_eq!(
        failed.envelope.parent_event_id,
        Some(in_its_place.envelope.event_id),
        "the failed chains on from what went out in the failure's place"
    );
}

pub(super) fn ends_on_the_refusal(outcome: &Result<InvocationOutcome, ExecutorError>) -> bool {
    matches!(
        outcome,
        Err(ExecutorError::InvocationFailed {
            kind: crate::events::FailureKind::PayloadTooLarge,
            ..
        })
    )
}

/// What the cost reports read once the projection has folded every event
/// on the stream, copies included: `spent`, from `calls` calls with
/// `input` tokens in between them, each counted once, in each of
/// `cost_of_invocation`, `cost_summary` and what `fq costs` and its
/// per-agent drill-down read (`Views::costs`, `Views::agent_costs`).
pub(super) async fn assert_the_cost_reports_count_each_call_once(
    world: &World,
    events: &[Event],
    spent: f64,
    calls: i64,
    input: u32,
) {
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
    let close = |figure: f64| (figure - spent).abs() < 1e-12;

    let run = projection
        .cost_of_invocation(&invocation_id)
        .await
        .unwrap()
        .unwrap_or_else(|| {
            panic!("cost_of_invocation: the run's cost is on record, ${spent} billed")
        });
    assert!(
        close(run.total_cost)
            && run.event_count == calls
            && run.total_input_tokens == i64::from(input),
        "cost_of_invocation: each call, once: {run:?}"
    );
    let agents = projection.cost_summary(Some(agent), None).await.unwrap();
    let [summary] = &agents[..] else {
        panic!("cost_summary: one agent: {agents:?}");
    };
    assert!(
        close(summary.total_cost) && summary.event_count == calls,
        "cost_summary: each call, once: {summary:?}"
    );

    ControlPlaneStore::open(&paths.control_plane).await.unwrap();
    let views = Views::open(&paths).await.unwrap();
    let report = views.costs(None, None, false).await.unwrap();
    assert!(
        close(report.total_cost),
        "fq costs reads ${}, billed ${spent}",
        report.total_cost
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
        close(invocation.total_cost) && invocation.event_count == calls,
        "fq costs: the run's cost, each call once: {invocation:?}"
    );
}

/// The one failing call, counted once by every cost report.
async fn assert_the_cost_reports_count_the_call_once(world: &World, events: &[Event]) {
    assert_the_cost_reports_count_each_call_once(world, events, billed(), 1, PROMPT).await;
}

/// **Red before issue 1202.** A billed call fails, and the broker refuses
/// its `llm.failure` for its size. The run publishes the very event less
/// its error message in its place, then ends on the refusal's `failed`, as
/// before. The call's usage and cost are on the stream, and every cost
/// report counts the call once.
#[tokio::test]
async fn a_failure_too_large_for_the_broker_goes_out_without_its_error_message() {
    let (world, broker) = a_world(Limit::UnderTheText).await;
    let outcome = world.run_with(&model()).await;
    assert!(
        ends_on_the_refusal(&outcome),
        "the refusal ends the run: {outcome:?}"
    );
    let events = world.sink.events();
    assert_the_cost_reports_count_the_call_once(&world, &events).await;

    let whole = the_whole_failure(&broker);
    assert_eq!(broker.refused().len(), 1, "the broker refused it alone");
    let copies = copies_in_its_place(&events, &whole, limit_under(&whole));
    let [in_its_place] = &copies[..] else {
        panic!("one copy: {copies:?}");
    };
    assert_eq!(
        kinds(&events),
        [
            "triggered",
            "llm_request",
            "llm_dispatched",
            "llm_failure",
            "failed",
            "invocation_archived",
        ],
        "the run's events"
    );
    assert_the_run_ended_on_the_refusal(&events, &whole, in_its_place, billed());
    assert_valid_trace(&events);
}

/// **Red before issue 1202.** The broker is away when what goes in the
/// failure's place is published: that publish fails, and the run is left in
/// flight with the call's cost on no event. The next start publishes it,
/// then ends the run on the refusal.
#[tokio::test]
async fn a_fault_at_the_failure_without_its_message_leaves_it_to_the_resume() {
    let (world, broker) = a_world(Limit::UnderTheText).await;
    // Counted per invocation, by the recording sink: the whole failure is
    // refused before it reaches it, and the fault falls on the next publish.
    world.sink.fail_publish_at_invocation_count(IN_ITS_PLACE);
    let outcome = world.run_with(&model()).await;
    assert!(
        matches!(outcome, Err(ExecutorError::Bus(BusError::Publish(_)))),
        "the fault: {outcome:?}"
    );
    let from = world.sink.events().len();
    world.sink.clear_fault();
    let resumed = world
        .runner
        .resume(&world.agent, &FixtureClient::new(), world.invocation_id())
        .await;
    assert!(
        ends_on_the_refusal(&resumed),
        "the resume ends the run on the refusal: {resumed:?}"
    );
    let events = world.sink.events();
    let whole = the_whole_failure(&broker);
    let copies = copies_in_its_place(&events, &whole, limit_under(&whole));
    assert_eq!(copies.len(), 1, "published once, by the resume");
    assert_eq!(
        kinds(&events[from..]),
        ["llm_failure", "failed", "invocation_archived"],
        "the resume's events"
    );
    assert_the_run_ended_on_the_refusal(&events, &whole, &copies[0], billed());
    assert_the_cost_reports_count_the_call_once(&world, &events).await;
}

/// **Red before issue 1202.** The run ended on the refusal, so its row is
/// finished. It keeps, as its copy of the call's `llm.failure`, the event
/// that went out without its error message; the message itself stays in
/// the row's `response`, as on every failed call's row. Nothing resumes a
/// run that has ended, so nothing publishes the copy again.
#[tokio::test]
async fn an_ended_runs_row_keeps_its_failure_without_the_message() {
    let (world, broker) = a_world(Limit::UnderTheText).await;
    let outcome = world.run_with(&model()).await;
    assert!(
        ends_on_the_refusal(&outcome),
        "the refusal ends the run: {outcome:?}"
    );
    let whole = the_whole_failure(&broker);
    let EventPayload::LlmFailure(failure) = &whole.payload else {
        unreachable!()
    };
    let invocation_id = world.invocation_id();
    let rows = world
        .store
        .list_llm_dispatches_for_invocation(&invocation_id.to_string())
        .await
        .unwrap();
    let [row] = &rows[..] else {
        panic!("one call: {rows:?}");
    };
    let kept = world
        .store
        .llm_failure_event(&row.invocation_id, &row.request_id)
        .await
        .unwrap()
        .expect("the row keeps a copy");
    assert_same_event(
        &Event::from_wire(kept.as_bytes()).unwrap(),
        &copies_in_its_place(&world.sink.events(), &whole, limit_under(&whole))[0],
        "the row keeps the llm.failure that went out without its error message",
    );
    assert_eq!(
        row.response.as_deref(),
        Some(failure.error_message.as_str()),
        "the error message stays in the row's response"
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

/// **Red before issue 1202.** The broker refuses the event without its
/// error message too. The run still ends on the refusal of the whole
/// failure, whose `failed` gives the whole event's size, not that of the
/// event refused after it; the call's cost is then in that `failed` alone.
#[tokio::test]
async fn a_failure_refused_without_its_message_too_ends_on_the_whole_refusal() {
    let (world, broker) = a_world(Limit::UnderEveryFailure).await;
    let outcome = world.run_with(&model()).await;
    assert!(ends_on_the_refusal(&outcome), "the run ends: {outcome:?}");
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
    let refused = broker.refused();
    assert_eq!(
        refused.len(),
        2,
        "the whole failure, then the one without its message: {:?}",
        kinds(&refused)
    );
    let EventPayload::LlmFailure(in_its_place) = &refused[1].payload else {
        unreachable!()
    };
    assert!(
        in_its_place.error_message.is_empty(),
        "the second refused is the one without its message: {in_its_place:?}"
    );
    let whole = the_whole_failure(&broker);
    the_refusals_failed(&events, &whole, limit_under(&whole), billed());
}

// What a resume does with a run whose failure went out without its error
// message, under any limit the broker comes back with.
mod resume;

// A sampling call's failure too large for the broker (issue 1167's call).
mod sampling;

// A drop of a run whose failure went out without its error message
// (issue 1169).
mod dropped;

// A provider's error text too long for the broker, at its real size.
mod real_size;
