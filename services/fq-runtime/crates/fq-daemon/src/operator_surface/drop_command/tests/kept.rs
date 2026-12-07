//! A drop of a run whose rows keep an event a resume would publish
//! (issue 1169).
//!
//! A model call closes its WAL row with the call's cost, keeps on the row
//! the event that carries that cost, its `llm.response` or its
//! `llm.failure`, and only then publishes it (issues 1108 and 1168). A bus
//! fault at that publish ends the run's drive and leaves the run in
//! flight, driven by nothing, with the call's cost on no event. A resume
//! publishes what the row keeps. These tests drop the run instead, through
//! the daemon's own handler, as `fq invocation drop` does.
//!
//! The runner is the daemon's, publishing on a real broker through a bus
//! that can be told to fail one publish. The stream is read back whole, so
//! a second copy of an event would be seen, and folded into a projection,
//! which is what `fq costs` reads.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

use super::*;
use fq_runtime::bus::{BusError, EventSink};
use fq_runtime::events::{Event, EventPayload, TokenUsage, TriggerSource};
use fq_runtime::llm::fixture::FixtureClient;
use fq_runtime::{ChatResponse, ProjectionStore};

/// What the run's one call is billed for, tokens in and out, at the
/// test's rates ($1 a million in, $5 out): $0.02.
const BILLED_TOKENS: (u32, u32) = (10_000, 2_000);

/// What the failing call's empty answer is billed for: its prompt, $0.001.
const EMPTY_PROMPT: u32 = 1_000;

/// The run's publishes: `triggered`, then its call's `llm.request`,
/// `llm.dispatched` and, fourth, the event that carries the call's cost.
const THE_CALLS_COST_EVENT: usize = 3;

/// The daemon's bus as its runner publishes through it, with one publish
/// that can be made to fail: the fault a run's drive ends on.
struct FaultyBus {
    bus: fq_runtime::EventBus,
    made: AtomicUsize,
    fail_at: AtomicUsize,
    /// The publish whose event reaches the broker, and whose publisher is
    /// told it failed: the acknowledgement was lost.
    lose_ack_at: AtomicUsize,
    refused: Mutex<Vec<Event>>,
}

/// Where a publish's fault falls.
#[derive(Clone, Copy)]
enum Fault {
    /// Before the broker: the event is lost.
    Lost,
    /// After it: the event is on the stream, and the publisher is told the
    /// publish failed.
    Landed,
}

impl FaultyBus {
    fn over(bus: fq_runtime::EventBus) -> Self {
        Self {
            bus,
            made: AtomicUsize::new(0),
            fail_at: AtomicUsize::new(usize::MAX),
            lose_ack_at: AtomicUsize::new(usize::MAX),
            refused: Mutex::new(Vec::new()),
        }
    }

    /// The publish numbered `index`, from zero over the bus's life, fails
    /// as `fault` says.
    fn fail_at(&self, index: usize, fault: Fault) {
        match fault {
            Fault::Lost => self.fail_at.store(index, SeqCst),
            Fault::Landed => self.lose_ack_at.store(index, SeqCst),
        }
    }

    /// The fault is over.
    fn clear(&self) {
        self.fail_at.store(usize::MAX, SeqCst);
        self.lose_ack_at.store(usize::MAX, SeqCst);
    }

    /// The publishes made so far, failed ones included.
    fn made(&self) -> usize {
        self.made.load(SeqCst)
    }

    /// The events whose publish failed.
    fn refused(&self) -> Vec<Event> {
        self.refused.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl EventSink for FaultyBus {
    async fn publish(&self, event: &Event) -> Result<u64, BusError> {
        let index = self.made.fetch_add(1, SeqCst);
        if index == self.fail_at.load(SeqCst) {
            self.refused.lock().unwrap().push(event.clone());
            return Err(BusError::Publish(
                "test: the broker is unreachable".to_string(),
            ));
        }
        let seq = self.bus.publish(event).await?;
        if index == self.lose_ack_at.load(SeqCst) {
            self.refused.lock().unwrap().push(event.clone());
            return Err(BusError::Publish(
                "test: the event landed and its acknowledgement was lost".to_string(),
            ));
        }
        Ok(seq)
    }

    fn check_size(&self, event: &Event, body_len: usize) -> Result<(), BusError> {
        EventSink::check_size(&self.bus, event, body_len)
    }
}

fn usage(input: u32, output: u32) -> TokenUsage {
    TokenUsage {
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        cache_write_5m_tokens: None,
        cache_write_1h_tokens: None,
        reasoning_tokens: None,
    }
}

/// The run's one answer: it reports its outcome, billed `BILLED_TOKENS`.
fn the_outcome() -> ChatResponse {
    ChatResponse {
        parts: fq_runtime::events::assistant_parts(
            None,
            vec![fq_runtime::events::MessageToolCall {
                tool_call_id: fq_runtime::events::ToolCallId::new("report-outcome").unwrap(),
                tool_name: fq_runtime::tools::REPORT_OUTCOME_CANONICAL_NAME.to_string(),
                parameters: serde_json::json!({"status": "success", "summary": "done"}),
            }],
        ),
        stop_reason: fq_runtime::events::StopReason::ToolUse,
        usage: usage(BILLED_TOKENS.0, BILLED_TOKENS.1),
        reported_cost_usd: None,
    }
}

/// An empty answer, billed for its prompt: a failed call (#447).
fn an_empty_answer() -> ChatResponse {
    ChatResponse {
        parts: vec![],
        stop_reason: fq_runtime::events::StopReason::EndTurn,
        usage: usage(EMPTY_PROMPT, 0),
        reported_cost_usd: None,
    }
}

/// A daemon's runner, stores and drop handler, on a broker of its own.
pub(super) struct Daemon {
    pub(super) bus: fq_runtime::EventBus,
    sink: Arc<FaultyBus>,
    runner: Arc<fq_runtime::ReducerRunner<fq_runtime::Harness>>,
    pub(super) deps: DropDeps,
    pub(super) worker_store: Arc<fq_runtime::WorkerStore>,
    pub(super) control_plane: Arc<fq_runtime::control_plane::store::ControlPlaneStore>,
    agent: fq_runtime::Agent,
    scratch: tempfile::TempDir,
    _nats: fq_test_support::NatsServer,
}

impl Daemon {
    pub(super) async fn start() -> Self {
        let nats = fq_test_support::NatsServer::start();
        let scratch = tempfile::tempdir().unwrap();
        let paths = fq_runtime::db::RuntimeDbPaths::under(scratch.path());
        let bus = fq_runtime::EventBus::connect(nats.url()).await.unwrap();
        let (projection, control_plane, worker_store) = super::the_daemons_stores(&paths).await;
        let sink = Arc::new(FaultyBus::over(bus.clone()));
        let mut pricing = std::collections::HashMap::new();
        pricing.insert(
            "claude-haiku".to_string(),
            fq_runtime::ModelPricing {
                input_per_million: 1.0,
                output_per_million: 5.0,
                cache_read_per_million: None,
                cache_write_per_million: None,
                cache_write_1h_per_million: None,
            },
        );
        let runner = Arc::new(fq_runtime::ReducerRunner::new(
            Arc::new(
                fq_runtime::ReducerContext::builder()
                    .tools(Arc::new(fq_runtime::ToolRegistry::with_builtins()))
                    .build(),
            ),
            Arc::new(
                fq_runtime::RunnerConfig::builder()
                    .event_sink(sink.clone() as Arc<dyn EventSink>)
                    .pricing(Arc::new(fq_runtime::PricingTable::from_map(pricing)))
                    .store(worker_store.clone())
                    .worker_id(
                        fq_runtime::worker::WorkerId::new(uuid::Uuid::now_v7().to_string())
                            .unwrap(),
                    )
                    .build(),
            ),
            fq_runtime::Harness::new(),
        ));
        let deps = DropDeps {
            bus: bus.clone(),
            projection,
            control_plane: control_plane.clone(),
            workers: fq_runtime::control_plane::dispatcher::WorkerPermits::new(runner.clone(), 1),
            worker_store: worker_store.clone(),
        };
        let agent = fq_runtime::Agent::builder()
            .id(format!("drop-kept-{}", uuid::Uuid::now_v7().simple()))
            .model("claude-haiku")
            .system_prompt("be brief")
            .budget(1.0)
            .build()
            .unwrap();
        Self {
            bus,
            sink,
            runner,
            deps,
            worker_store,
            control_plane,
            agent,
            scratch,
            _nats: nats,
        }
    }

    /// Run the agent on `answer`, with the bus failing the publish of the
    /// event that carries the call's cost, which must be of `kind`. The
    /// fault ends the run's drive and leaves it in flight; then the fault
    /// is over. Returns the run's id and the event its row keeps.
    async fn a_run_stopped_at_its_cost(&self, answer: ChatResponse, kind: &str) -> (String, Event) {
        self.a_run_faulted_at_its_cost(answer, kind, Fault::Lost)
            .await
    }

    /// [`Self::a_run_stopped_at_its_cost`], with the fault falling as
    /// `fault` says: a `Landed` event is on the stream once already.
    async fn a_run_faulted_at_its_cost(
        &self,
        answer: ChatResponse,
        kind: &str,
        fault: Fault,
    ) -> (String, Event) {
        let llm = FixtureClient::new();
        llm.push_response(answer);
        self.sink.fail_at(THE_CALLS_COST_EVENT, fault);
        let outcome = self
            .runner
            .run(
                &self.agent,
                &llm,
                TriggerSource::Manual,
                None,
                serde_json::json!("go"),
            )
            .await;
        self.sink.clear();
        assert!(
            matches!(outcome, Err(fq_runtime::ExecutorError::Bus(_))),
            "the bus fault ends the run's drive: {outcome:?}"
        );
        let refused = self.sink.refused();
        let [lost] = &refused[..] else {
            panic!("one publish was refused: {refused:?}");
        };
        assert_eq!(
            lost.payload.event_type(),
            kind,
            "the publish the fault fell at"
        );
        let in_flight = self
            .worker_store
            .find_in_flight_invocations()
            .await
            .unwrap();
        let [row] = &in_flight[..] else {
            panic!("the fault left the run in flight: {in_flight:?}");
        };
        let stream = self.stream_with_seqs().await;
        let copies = stream
            .iter()
            .filter(|(_, event)| event.envelope.event_id == lost.envelope.event_id)
            .count();
        match fault {
            Fault::Lost => assert_eq!(
                copies, 0,
                "until something publishes it, the call's cost is on no event"
            ),
            Fault::Landed => assert_eq!(copies, 1, "the event landed"),
        }
        // The daemon's projection consumer has folded what went out, as it
        // has by the time an operator looks the run up to drop it.
        for (seq, event) in &stream {
            self.deps
                .projection
                .insert_event(event, Some(*seq))
                .await
                .unwrap();
        }
        (row.invocation_id.clone(), lost.clone())
    }

    /// `fq invocation drop` of `invocation_id`, as an operator issues it.
    pub(super) async fn drop_it(
        &self,
        invocation_id: &str,
    ) -> Result<fq_ops::Receipt, fq_edge::wire::WireError> {
        drop_command(
            &self.deps,
            self.runner.as_ref(),
            DropCommandInput {
                invocation_id: invocation_id.to_string(),
                reason: Some("stuck".to_string()),
                live: false,
            },
            &fq_edge::CallContext::none(),
        )
        .await
    }

    /// Every event on the stream, in stream order.
    pub(super) async fn on_the_stream(&self) -> Vec<Event> {
        self.stream_with_seqs()
            .await
            .into_iter()
            .map(|(_, event)| event)
            .collect()
    }

    async fn stream_with_seqs(&self) -> Vec<(u64, Event)> {
        use futures::StreamExt;
        let stream = self
            .bus
            .jetstream()
            .get_stream(fq_runtime::bus::STREAM_NAME)
            .await
            .unwrap();
        let mut consumer = stream
            .create_consumer(async_nats::jetstream::consumer::pull::OrderedConfig {
                filter_subject: "fq.agent.>".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        let pending = consumer.info().await.unwrap().num_pending;
        let mut messages = consumer.messages().await.unwrap().take(pending as usize);
        let mut events = Vec::new();
        while let Some(message) = messages.next().await {
            let message = message.unwrap();
            let seq = message.info().unwrap().stream_sequence;
            events.push((seq, Event::from_wire(&message.payload).unwrap()));
        }
        events
    }

    /// A projection folded from every event on the stream, as the daemon's
    /// projection consumer folds them: what `fq costs` reads.
    async fn projection(&self) -> ProjectionStore {
        let projection = super::a_projection(&self.scratch.path().join("folded.db")).await;
        for (seq, event) in self.stream_with_seqs().await {
            projection.insert_event(&event, Some(seq)).await.unwrap();
        }
        projection
    }

    /// The drop's event on the stream, as JSON: one, for `invocation_id`.
    pub(super) async fn the_drop(&self, invocation_id: &str) -> serde_json::Value {
        let drops: Vec<Event> = self
            .on_the_stream()
            .await
            .into_iter()
            .filter(|event| {
                event.envelope.invocation_id.to_string() == invocation_id
                    && matches!(event.payload, EventPayload::InvocationOperatorRecovered(_))
            })
            .collect();
        let [drop] = &drops[..] else {
            panic!("one drop on the stream: {drops:?}");
        };
        serde_json::to_value(drop).unwrap()
    }
}

/// What the run's WAL rows say it cost: the sum of its calls' costs.
async fn cost_in_the_rows(daemon: &Daemon, invocation_id: &str) -> f64 {
    daemon
        .worker_store
        .list_llm_dispatches_for_invocation(invocation_id)
        .await
        .unwrap()
        .iter()
        .filter_map(|row| row.cost_usd)
        .sum()
}

/// The kept event is on the stream once, itself, before the drop; the
/// projection folded from the stream counts the call's cost once, as
/// billed; and the drop carries the run's totals: `llm_calls` of the run's
/// calls produced an outcome, and it cost what it was billed.
async fn assert_kept_and_counted_once(
    daemon: &Daemon,
    invocation_id: &str,
    kept: &Event,
    billed: f64,
    llm_calls: u32,
) {
    assert_the_event_is_out_once(daemon, invocation_id, kept, billed).await;
    assert_the_drop_carries(daemon, invocation_id, billed, llm_calls).await;
}

/// The kept event is on the stream once, itself, before the drop, and the
/// projection folded from the stream counts the call's cost once, as
/// billed.
async fn assert_the_event_is_out_once(
    daemon: &Daemon,
    invocation_id: &str,
    kept: &Event,
    billed: f64,
) {
    let stream = daemon.on_the_stream().await;
    let copies: Vec<usize> = stream
        .iter()
        .enumerate()
        .filter(|(_, event)| event.envelope.event_id == kept.envelope.event_id)
        .map(|(at, _)| at)
        .collect();
    let [at] = copies[..] else {
        panic!(
            "the {} the run's row kept is on the stream once, found {} copies: {:?}",
            kept.payload.event_type(),
            copies.len(),
            stream
                .iter()
                .map(|event| event.payload.event_type())
                .collect::<Vec<_>>()
        );
    };
    assert_eq!(
        serde_json::to_value(&stream[at]).unwrap(),
        serde_json::to_value(kept).unwrap(),
        "the copy on the stream is the event the row kept, itself"
    );
    let drop_at = stream
        .iter()
        .position(|event| matches!(event.payload, EventPayload::InvocationOperatorRecovered(_)))
        .expect("the drop is on the stream");
    assert!(at < drop_at, "the kept event goes out before the drop");

    let projection = daemon.projection().await;
    let run = projection
        .cost_of_invocation(invocation_id)
        .await
        .unwrap()
        .expect("the run's cost is on record");
    assert!(
        (run.total_cost - billed).abs() < 1e-12 && run.event_count == 1,
        "the projection counts the call once, at {billed}: {run:?}"
    );
    let agents = projection
        .cost_summary(Some(daemon.agent.id().as_str()), None)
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

/// The drop carries the run's totals: `llm_calls` of the run's calls
/// produced an outcome, none of its tool calls completed, and it cost
/// what it was billed.
async fn assert_the_drop_carries(
    daemon: &Daemon,
    invocation_id: &str,
    billed: f64,
    llm_calls: u32,
) {
    let drop = daemon.the_drop(invocation_id).await;
    let totals = &drop["payload"]["payload"]["totals"];
    assert_eq!(
        (
            totals["total_llm_calls"].as_u64(),
            totals["total_tool_calls"].as_u64()
        ),
        (Some(u64::from(llm_calls)), Some(0)),
        "the drop carries the run's call counts: {drop}"
    );
    let total_cost = totals["total_cost"]
        .as_f64()
        .unwrap_or_else(|| panic!("the drop carries the run's cost: {drop}"));
    assert!(
        (total_cost - billed).abs() < 1e-12,
        "the drop carries the run's cost, {billed}, not {total_cost}"
    );
}

/// **Red before issue 1169.** A run's one call is billed and its row
/// closed, and the bus fault falls at its `llm.response`, which the row
/// keeps. An operator drops the run. The call's `llm.response` goes out
/// once, itself, before the drop; every cost report counts the call once;
/// and the drop carries the run's totals.
#[tokio::test]
async fn a_dropped_runs_kept_response_reaches_the_stream_once_and_the_drop_carries_its_totals() {
    let daemon = Daemon::start().await;
    let (invocation_id, kept) = daemon
        .a_run_stopped_at_its_cost(the_outcome(), "llm_response")
        .await;
    let billed = cost_in_the_rows(&daemon, &invocation_id).await;
    assert!(
        (billed - 0.02).abs() < 1e-12,
        "the call's row records what it was billed: {billed}"
    );

    daemon
        .drop_it(&invocation_id)
        .await
        .unwrap_or_else(|refused| panic!("the drop is refused: {refused:?}"));

    assert_kept_and_counted_once(&daemon, &invocation_id, &kept, billed, 1).await;
}

/// **Red before issue 1169.** A run's one call comes back empty and is
/// billed for its prompt; its row is closed `is_error`, and the bus fault
/// falls at its `llm.failure`, which the row keeps. An operator drops the
/// run. The call's `llm.failure` goes out once, itself, before the drop;
/// every cost report counts the call once; and the drop carries the run's
/// totals, with no call that produced an outcome.
#[tokio::test]
async fn a_dropped_runs_kept_failure_reaches_the_stream_once_and_the_drop_carries_its_totals() {
    let daemon = Daemon::start().await;
    let (invocation_id, kept) = daemon
        .a_run_stopped_at_its_cost(an_empty_answer(), "llm_failure")
        .await;
    let billed = cost_in_the_rows(&daemon, &invocation_id).await;
    assert!(
        (billed - 0.001).abs() < 1e-12,
        "the failed call's row records what it was billed: {billed}"
    );

    daemon
        .drop_it(&invocation_id)
        .await
        .unwrap_or_else(|refused| panic!("the drop is refused: {refused:?}"));

    assert_kept_and_counted_once(&daemon, &invocation_id, &kept, billed, 0).await;
}

/// **Red before issue 1169.** A drop of a run whose rows this daemon holds,
/// and is not driving, carries the run's totals as its rows record them:
/// what every completed call cost, and how many produced an outcome. The
/// run here is the one of the first test, whose rows record one call.
#[tokio::test]
async fn a_drop_of_a_run_whose_rows_are_here_carries_its_totals() {
    let daemon = Daemon::start().await;
    let (invocation_id, _) = daemon
        .a_run_stopped_at_its_cost(the_outcome(), "llm_response")
        .await;
    let billed = cost_in_the_rows(&daemon, &invocation_id).await;

    daemon
        .drop_it(&invocation_id)
        .await
        .unwrap_or_else(|refused| panic!("the drop is refused: {refused:?}"));

    assert_the_drop_carries(&daemon, &invocation_id, billed, 1).await;
}

/// A drop of a run this daemon holds no row of, which another daemon ran:
/// its control-plane row names that daemon's worker. The drop cannot know
/// what the run spent, and says nothing of its totals, rather than zero.
#[tokio::test]
async fn a_drop_of_a_run_with_no_rows_here_says_nothing_of_its_totals() {
    use fq_runtime::control_plane::store::OwnerStatus;
    let daemon = Daemon::start().await;
    let invocation_id = uuid::Uuid::now_v7().to_string();
    daemon
        .control_plane
        .upsert_invocation_ownership(
            &invocation_id,
            "another-daemon",
            1_000,
            OwnerStatus::InFlight,
        )
        .await
        .unwrap();

    daemon
        .drop_it(&invocation_id)
        .await
        .unwrap_or_else(|refused| panic!("the drop is refused: {refused:?}"));

    let drop = daemon.the_drop(&invocation_id).await;
    let payload = drop["payload"]["payload"]
        .as_object()
        .expect("the drop's payload");
    assert!(
        !payload.contains_key("totals"),
        "a drop that cannot know the run's totals leaves them out: {drop}"
    );
}

/// The call's `llm.response` reached the broker, and the run's drive ended
/// on its lost acknowledgement, so the row still keeps it. The drop cannot
/// tell this from a lost publish, and publishes it again: the very event,
/// under its `event_id`, which the broker drops as a duplicate inside its
/// window. The stream holds it once, and the projection counts the call
/// once.
#[tokio::test]
async fn a_kept_response_that_had_landed_is_on_the_stream_once_after_the_drop() {
    let daemon = Daemon::start().await;
    let (invocation_id, kept) = daemon
        .a_run_faulted_at_its_cost(the_outcome(), "llm_response", Fault::Landed)
        .await;
    let billed = cost_in_the_rows(&daemon, &invocation_id).await;
    let made = daemon.sink.made();

    daemon
        .drop_it(&invocation_id)
        .await
        .unwrap_or_else(|refused| panic!("the drop is refused: {refused:?}"));

    assert_eq!(
        daemon.sink.made(),
        made + 1,
        "the drop publishes the kept event again"
    );
    assert_kept_and_counted_once(&daemon, &invocation_id, &kept, billed, 1).await;
}

/// The drop's publish of the kept event fails. The drop is refused with
/// nothing of it published, so the run is not ended with its call's cost
/// on no event; the row keeps its copy. The operator's next drop publishes
/// it, and goes out.
#[tokio::test]
async fn a_drop_whose_kept_event_cannot_go_out_is_refused_and_the_next_goes_out() {
    let daemon = Daemon::start().await;
    let (invocation_id, kept) = daemon
        .a_run_stopped_at_its_cost(the_outcome(), "llm_response")
        .await;
    let billed = cost_in_the_rows(&daemon, &invocation_id).await;
    daemon.sink.fail_at(daemon.sink.made(), Fault::Lost);

    let refused = daemon.drop_it(&invocation_id).await;
    daemon.sink.clear();

    assert!(
        matches!(&refused, Err(WireError::Internal { message })
            if message.contains("was not dropped") && message.contains("could not be published")),
        "the drop is refused, as the daemon's failure: {refused:?}"
    );
    assert!(
        !daemon
            .on_the_stream()
            .await
            .iter()
            .any(|event| matches!(event.payload, EventPayload::InvocationOperatorRecovered(_))),
        "nothing of the drop is published"
    );
    assert_eq!(
        daemon
            .worker_store
            .unpublished_llm_responses(&invocation_id)
            .await
            .unwrap()
            .len(),
        1,
        "the row keeps its copy"
    );

    daemon
        .drop_it(&invocation_id)
        .await
        .unwrap_or_else(|refused| panic!("the next drop is refused: {refused:?}"));
    assert_kept_and_counted_once(&daemon, &invocation_id, &kept, billed, 1).await;
}

/// A runner that drives nothing, and notes what the drop asks it, in
/// order, and whether the run's listing was held when the drop asked what
/// the run's rows keep.
struct OrderProbe {
    workers: Arc<fq_runtime::control_plane::dispatcher::WorkerPermits>,
    asked: Mutex<Vec<&'static str>>,
    held: Mutex<Option<bool>>,
}

impl DriveHalts for OrderProbe {
    fn active_agent(&self, _: &uuid::Uuid) -> Option<fq_runtime::AgentId> {
        self.asked.lock().unwrap().push("active_agent");
        None
    }

    fn arm_halt(&self, _: uuid::Uuid) -> Option<fq_runtime::worker::ArmedHalt> {
        self.asked.lock().unwrap().push("arm_halt");
        None
    }

    /// Held by the drop, the listing cannot be held again: the second
    /// hold waits.
    async fn before_drop(
        &self,
        invocation_id: uuid::Uuid,
    ) -> Result<Option<fq_runtime::events::RecordedTotals>, fq_runtime::ExecutorError> {
        self.asked.lock().unwrap().push("before_drop");
        let again = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            self.workers.hold_for_drop(&invocation_id.to_string()),
        )
        .await;
        *self.held.lock().unwrap() = Some(again.is_err());
        Ok(None)
    }
}

/// What the run's rows keep is asked for only once the drop holds the run
/// and the runner has said whether it drives it: a run deferred for a rate
/// limit, or queued for a worker permit, cannot start between the drop's
/// reading of its rows and the drop itself, and a run the runner drives is
/// known to be live. The run here is listed as deferred.
#[tokio::test]
async fn what_the_rows_keep_is_asked_for_only_once_the_run_is_held_and_the_arm_answered() {
    use fq_runtime::control_plane::store::OwnerStatus;
    let daemon = Daemon::start().await;
    let invocation_id = uuid::Uuid::now_v7();
    daemon
        .control_plane
        .upsert_invocation_ownership(
            &invocation_id.to_string(),
            "this-daemon",
            1_000,
            OwnerStatus::InFlight,
        )
        .await
        .unwrap();
    let _deferred = daemon
        .deps
        .workers
        .list_deferred(invocation_id)
        .expect("the run is listed, deferred");
    let probe = OrderProbe {
        workers: daemon.deps.workers.clone(),
        asked: Mutex::new(Vec::new()),
        held: Mutex::new(None),
    };

    drop_command(
        &daemon.deps,
        &probe,
        DropCommandInput {
            invocation_id: invocation_id.to_string(),
            reason: None,
            live: false,
        },
        &fq_edge::CallContext::none(),
    )
    .await
    .unwrap_or_else(|refused| panic!("the drop is refused: {refused:?}"));

    assert_eq!(
        *probe.asked.lock().unwrap(),
        ["active_agent", "before_drop"],
        "the runner is asked whether it drives the run before what its rows keep"
    );
    assert_eq!(
        *probe.held.lock().unwrap(),
        Some(true),
        "the run was held when the drop asked what its rows keep"
    );
}

/// This daemon's worker store cannot be read: its runs table is out of
/// reach. Whether a run's rows keep an event for a resume cannot be
/// checked, so the drop of a run this daemon is not driving is refused,
/// even one with no rows here, which a drop that read nothing as no rows
/// would let through. The refusal is the daemon's failure, an internal
/// error naming the store, and nothing of the drop is published.
#[tokio::test]
async fn a_drop_on_a_daemon_whose_worker_store_cannot_be_read_is_refused() {
    use fq_runtime::control_plane::store::OwnerStatus;
    let daemon = Daemon::start().await;
    let invocation_id = uuid::Uuid::now_v7().to_string();
    daemon
        .control_plane
        .upsert_invocation_ownership(
            &invocation_id,
            "another-daemon",
            1_000,
            OwnerStatus::InFlight,
        )
        .await
        .unwrap();
    let worker = fq_runtime::db::RuntimeDbPaths::under(daemon.scratch.path()).worker;
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", worker.display()))
        .await
        .unwrap();
    sqlx::query("ALTER TABLE invocation_state RENAME TO invocation_state_out_of_reach")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    let refused = daemon.drop_it(&invocation_id).await;

    assert!(
        matches!(&refused, Err(WireError::Internal { message })
            if message.contains("worker store") && message.contains("could not be checked")),
        "the drop is refused, as the daemon's failure, naming the store: {refused:?}"
    );
    assert!(
        !daemon
            .on_the_stream()
            .await
            .iter()
            .any(|event| matches!(event.payload, EventPayload::InvocationOperatorRecovered(_))),
        "nothing of the drop is published"
    );
}
