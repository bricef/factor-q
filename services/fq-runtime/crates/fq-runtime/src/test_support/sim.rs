//! The hermetic sim world (reducer verification plan, slice 3).
//!
//! Runs a real [`ReducerRunner`] with every platform dependency
//! swapped for a deterministic in-process double: a scripted LLM
//! ([`FixtureClient`]), a scripted recording tool, an in-memory
//! [`EventSink`] with publish-fault injection, a counter-based
//! [`Clock`], and a tempdir [`WorkerStore`]. No NATS, no network, no
//! wall clock — the same scripts and seed produce the same trace,
//! which is what slices 4–7 (resume equivalence, crash DST, budget
//! properties, soak) build on.
//!
//! A "crash" here is a publish fault at a chosen operation index:
//! the sink returns an error, the runner surfaces it, and
//! [`SimWorld::resume`] reopens the same store with fresh doubles and
//! drives recovery — fault points sit between our operations, exactly
//! as the plan's crash semantics prescribe.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use serde_json::{Value, json};
use tempfile::TempDir;

use crate::agent::Agent;
use crate::bus::BusError;
use crate::events::{Event, EventPayload, TriggerSource};
use crate::llm::fixture::FixtureClient;
use crate::pricing::PricingTable;
use crate::tools::ToolRegistry;
use crate::worker::reducer::runner::{
    Clock, EventSink, ReducerContext, ReducerRunner, RunnerConfig,
};
use crate::worker::store::WorkerStore;
use crate::worker::{DrainSignal, ExecutorError, InvocationOutcome, WorkerId};
use fq_tools::{Tool, ToolContext, ToolError, ToolResult};

tokio::task_local! {
    /// The invocation ordinal a sim task runs under (parallel-workers
    /// Phase 2, audit H1). [`SimWorld::run_many`] scopes each spawned
    /// invocation with its ordinal so [`SimClock::rand_u64`] draws from
    /// a per-invocation stream derived from `(seed, ordinal)` — an
    /// invocation's entropy sequence is then independent of how the
    /// scheduler interleaves its siblings, so its per-invocation trace
    /// signature reproduces even when the global interleaving doesn't.
    static SIM_INVOCATION_ORDINAL: usize;
}

/// Deterministic time + entropy: a strictly monotonic millisecond
/// counter and a seeded xorshift stream.
pub struct SimClock {
    /// Global monotonic milliseconds. Deliberately shared across
    /// concurrent invocations: the draw *order* is the interleaving
    /// record the concurrent oracle's overlap gauge reads.
    ms: AtomicU64,
    /// The un-scoped entropy stream — serial tests draw from here,
    /// bit-identical to the pre-Phase-2 behavior.
    rng: AtomicU64,
    seed: u64,
    /// Per-invocation xorshift states, keyed by ordinal, derived
    /// lazily from `(seed, ordinal)`.
    streams: Mutex<std::collections::HashMap<usize, u64>>,
}

impl SimClock {
    pub fn new(seed: u64) -> Self {
        Self {
            ms: AtomicU64::new(1_000_000),
            // Xorshift must not start at zero.
            rng: AtomicU64::new(seed.max(1)),
            seed,
            streams: Mutex::new(std::collections::HashMap::new()),
        }
    }

    fn derive_stream(seed: u64, ordinal: usize) -> u64 {
        // SplitMix-style spread so adjacent ordinals land far apart;
        // xorshift must not start at zero.
        (seed ^ (ordinal as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15)).max(1)
    }

    fn step_xorshift(x: &mut u64) -> u64 {
        *x ^= *x << 13;
        *x ^= *x >> 7;
        *x ^= *x << 17;
        *x
    }
}

impl Clock for SimClock {
    fn now_ms(&self) -> u64 {
        self.ms.fetch_add(1, Ordering::SeqCst)
    }

    fn unix_now_ms(&self) -> i64 {
        self.ms.fetch_add(1, Ordering::SeqCst) as i64
    }

    fn rand_u64(&self) -> u64 {
        // Inside a `run_many` invocation task: draw from that
        // invocation's own stream. Outside (every serial test): the
        // shared stream, unchanged.
        if let Ok(ordinal) = SIM_INVOCATION_ORDINAL.try_with(|o| *o) {
            let mut streams = self.streams.lock().unwrap();
            let state = streams
                .entry(ordinal)
                .or_insert_with(|| Self::derive_stream(self.seed, ordinal));
            return Self::step_xorshift(state);
        }
        self.rng
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |mut x| {
                Some(Self::step_xorshift(&mut x))
            })
            .expect("fetch_update with Some never fails")
    }
}

/// The largest `max_payload` a NATS server can be configured with
/// (64 MiB): the limit a [`RecordingSink`] enforces until a test sets its
/// own. High enough that no sim script reaches it, so every sim run goes
/// through the bus's size guard without any of them being refused by it.
pub const SIM_MAX_PAYLOAD: usize = 64 * 1024 * 1024;

/// In-memory [`EventSink`] that records every published event and can
/// inject a publish fault at a chosen operation index. Like the bus, it
/// refuses an event larger on the wire than its `max_payload`
/// ([`SIM_MAX_PAYLOAD`] unless set), by the bus's own rule (#828).
pub struct RecordingSink {
    events: Mutex<Vec<Event>>,
    /// What the sink refused, in order: the events an injected crash
    /// lost, so a heal can be compared against the event itself, and the
    /// events too large for `max_payload`.
    refused: Mutex<Vec<Event>>,
    max_payload: AtomicUsize,
    fail_at: AtomicUsize,
    /// One-shot fault after the publish (see [`Self::lose_ack_at`]).
    lose_ack_at: AtomicUsize,
    /// One-shot fault keyed by per-invocation publish count (see
    /// [`Self::fail_publish_at_invocation_count`]); the per-invocation
    /// counts live in `per_invocation_published`.
    fail_at_invocation_count: Mutex<Option<usize>>,
    per_invocation_published: Mutex<std::collections::HashMap<uuid::Uuid, usize>>,
    /// Armed graceful drain (ADR-0027): when the publish count first
    /// reaches the index, request the `DrainSignal` once, then disarm.
    /// Distinct from `fail_at` — the publish still succeeds; the drain
    /// takes effect at the reducer's next step-boundary poll.
    drain_arm: Mutex<Option<(usize, DrainSignal)>>,
}

impl Default for RecordingSink {
    fn default() -> Self {
        Self::new()
    }
}

impl RecordingSink {
    pub fn new() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
            refused: Mutex::new(Vec::new()),
            max_payload: AtomicUsize::new(SIM_MAX_PAYLOAD),
            fail_at: AtomicUsize::new(usize::MAX),
            lose_ack_at: AtomicUsize::new(usize::MAX),
            fail_at_invocation_count: Mutex::new(None),
            per_invocation_published: Mutex::new(std::collections::HashMap::new()),
            drain_arm: Mutex::new(None),
        }
    }

    /// Set the largest serialised event the sink accepts, as a broker's
    /// `max_payload` does. Takes effect from the next publish, so a test
    /// can run under one limit and resume under another.
    pub fn set_max_payload(&self, limit: usize) {
        self.max_payload.store(limit, Ordering::SeqCst);
    }

    /// Inject a fault: the publish with this zero-based index (over
    /// the sink's lifetime) fails, simulating a crash at that
    /// operation boundary.
    pub fn fail_publish_at(&self, index: usize) {
        self.fail_at.store(index, Ordering::SeqCst);
    }

    /// Inject a fault after the publish with this zero-based index: the
    /// event reaches the stream, and the publisher is told the publish
    /// failed, once. The broker stored it and the acknowledgement was
    /// lost, or the daemon stopped before it acted on it.
    pub fn lose_ack_at(&self, index: usize) {
        self.lose_ack_at.store(index, Ordering::SeqCst);
    }

    /// Inject a fault keyed by *per-invocation* publish count
    /// (parallel-workers Phase 2): the first invocation to attempt its
    /// `nth` (zero-based) publish fails that one publish, exactly once.
    /// Under concurrency a global publish index lands on a
    /// nondeterministic invocation; a per-invocation count pins the
    /// crash to a well-defined point in *some* invocation's own arc,
    /// which is what the per-invocation recovery invariants need.
    pub fn fail_publish_at_invocation_count(&self, nth: usize) {
        *self.fail_at_invocation_count.lock().unwrap() = Some(nth);
    }

    /// Clear the fault so a resumed run can publish normally.
    pub fn clear_fault(&self) {
        self.fail_at.store(usize::MAX, Ordering::SeqCst);
        self.lose_ack_at.store(usize::MAX, Ordering::SeqCst);
        *self.fail_at_invocation_count.lock().unwrap() = None;
    }

    /// Arm a graceful drain (ADR-0027): when the publish count first
    /// reaches `index`, request `signal` once and disarm. Unlike
    /// [`Self::fail_publish_at`] that publish still *succeeds* — the
    /// drain is observed at the reducer loop's next step-boundary poll,
    /// suspending the invocation there.
    pub fn drain_at_publish(&self, index: usize, signal: DrainSignal) {
        *self.drain_arm.lock().unwrap() = Some((index, signal));
    }

    /// Disarm any pending drain injection.
    pub fn clear_drain(&self) {
        *self.drain_arm.lock().unwrap() = None;
    }

    /// Everything successfully published so far.
    pub fn events(&self) -> Vec<Event> {
        self.events.lock().unwrap().clone()
    }

    /// Every event the sink refused: an injected fault's, from either
    /// [`Self::fail_publish_at`] or
    /// [`Self::fail_publish_at_invocation_count`], or one larger than its
    /// `max_payload`.
    pub fn refused(&self) -> Vec<Event> {
        self.refused.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl EventSink for RecordingSink {
    async fn publish(&self, event: &Event) -> Result<u64, BusError> {
        let mut events = self.events.lock().unwrap();
        if events.len() >= self.fail_at.load(Ordering::SeqCst) {
            self.refused.lock().unwrap().push(event.clone());
            return Err(BusError::Publish("sim: injected publish fault".to_string()));
        }
        // The bus's size guard, by the bus's own rule: the JSON and the
        // header the bus would send with it.
        let body_len = serde_json::to_vec(event)
            .map_err(BusError::Serialise)?
            .len();
        if let Err(refusal) = self.check_size(event, body_len) {
            self.refused.lock().unwrap().push(event.clone());
            return Err(refusal);
        }
        // Per-invocation-count fault (Phase 2): fire once, on the first
        // invocation whose own publish count reaches the armed value.
        {
            let mut count_arm = self.fail_at_invocation_count.lock().unwrap();
            if let Some(nth) = *count_arm {
                let mut counts = self.per_invocation_published.lock().unwrap();
                let count = counts.entry(event.envelope.invocation_id).or_insert(0);
                if *count >= nth {
                    *count_arm = None;
                    self.refused.lock().unwrap().push(event.clone());
                    return Err(BusError::Publish(
                        "sim: injected per-invocation publish fault".to_string(),
                    ));
                }
                *count += 1;
            }
        }
        // Graceful-drain injection (ADR-0027): at the armed publish
        // index request the drain once (the publish still succeeds); the
        // reducer loop suspends at its next step-boundary poll.
        let mut arm = self.drain_arm.lock().unwrap();
        let ready = arm
            .as_ref()
            .is_some_and(|(index, _)| events.len() >= *index);
        if ready && let Some((_, signal)) = arm.take() {
            signal.request();
        }
        drop(arm);
        events.push(event.clone());
        if events.len() - 1 == self.lose_ack_at.load(Ordering::SeqCst) {
            self.lose_ack_at.store(usize::MAX, Ordering::SeqCst);
            return Err(BusError::Publish(
                "sim: the event landed and its acknowledgement was lost".to_string(),
            ));
        }
        // The sim's "stream sequence": 1-based position in the recorded
        // log — deterministic, monotonic, exactly what JetStream would
        // hand back.
        Ok(events.len() as u64)
    }

    fn check_size(&self, event: &Event, body_len: usize) -> Result<(), BusError> {
        let limit = self.max_payload.load(Ordering::SeqCst);
        crate::bus::size::check_event_size(event, body_len, limit)
    }
}

/// A scripted tool that records every dispatch — the observable that
/// makes the tool-idempotency assumption checkable (claim R3's
/// at-most-once assertion).
pub struct ScriptedTool {
    name: String,
    outputs: Mutex<VecDeque<ToolResult>>,
    dispatches: Arc<Mutex<Vec<Value>>>,
    sampling: Mutex<SimSampling>,
}

/// The MCP server behind a sampling [`ScriptedTool`] (#824): the server
/// name its requests are attributed to, as the agent's grant names it.
pub const SIM_SAMPLING_SERVER: &str = "sim-server";

/// What one `sampling/createMessage` from a [`ScriptedTool`] came back as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SampledOutcome {
    /// The runner ran the model call and returned its result.
    Answered,
    /// The runner declined it (a failed model call declines, ADR-0018).
    Declined(String),
    /// Nothing serviced it — the case for a resumed run, which has no
    /// server channel (ADR-0018 §5).
    Unserviced,
}

/// The sampling side of a [`ScriptedTool`]: which dispatches sample and
/// how many times, where their requests go, and what each one came back
/// as.
#[derive(Default)]
struct SimSampling {
    on_dispatch: std::collections::HashMap<usize, usize>,
    sender: Option<tokio::sync::mpsc::UnboundedSender<crate::mcp::ServerRequest>>,
    outcomes: Vec<SampledOutcome>,
}

impl ScriptedTool {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            outputs: Mutex::new(VecDeque::new()),
            dispatches: Arc::new(Mutex::new(Vec::new())),
            sampling: Mutex::new(SimSampling::default()),
        }
    }

    /// Make the dispatches at these ordinals (0-based, counted across a
    /// crash and its resume) issue one `sampling/createMessage` before
    /// returning, the way an MCP tool whose server samples does.
    pub fn sample_on(&self, ordinals: &[usize]) {
        self.sample_times_on(ordinals, 1);
    }

    /// Like [`sample_on`](Self::sample_on), but each of these dispatches
    /// issues `times` requests back to back, each waiting for its reply
    /// before the next — a server that holds one `tools/call` open while
    /// it samples in a loop (#831).
    pub fn sample_times_on(&self, ordinals: &[usize], times: usize) {
        self.sampling
            .lock()
            .unwrap()
            .on_dispatch
            .extend(ordinals.iter().map(|&ordinal| (ordinal, times)));
    }

    /// The channel the runner services this tool's sampling requests on,
    /// for [`SimWorld::run_with_sampling`]. Without one a sampling
    /// dispatch goes [`SampledOutcome::Unserviced`].
    pub fn sampling_channel(&self) -> crate::worker::reducer::runner::SamplingChannel {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        self.sampling.lock().unwrap().sender = Some(sender);
        crate::worker::reducer::runner::SamplingChannel::new(SIM_SAMPLING_SERVER, receiver)
    }

    /// What each sampling request so far came back as, in order.
    pub fn sampled(&self) -> Vec<SampledOutcome> {
        self.sampling.lock().unwrap().outcomes.clone()
    }

    async fn sample(&self) -> SampledOutcome {
        use crate::mcp::ServerRequest;
        let Some(sender) = self.sampling.lock().unwrap().sender.clone() else {
            return SampledOutcome::Unserviced;
        };
        let request = crate::mcp::sampling_request_from_wire(json!({
            "messages": [{"role": "user", "content": {"type": "text", "text": "sample me"}}],
            "maxTokens": 50
        }))
        .expect("sampling params");
        let (reply, answer) = tokio::sync::oneshot::channel();
        // A send fails once the run that owned the receiver is gone.
        if sender
            .send(ServerRequest::Sampling { request, reply })
            .is_err()
        {
            return SampledOutcome::Unserviced;
        }
        match answer.await {
            Ok(Ok(_)) => SampledOutcome::Answered,
            Ok(Err(declined)) => SampledOutcome::Declined(declined.message.to_string()),
            Err(_) => SampledOutcome::Unserviced,
        }
    }

    /// Queue the next output (defaults to `"sim-ok"` when the queue
    /// runs dry, so scripts only need to specify what matters).
    pub fn push_output(&self, result: ToolResult) {
        self.outputs.lock().unwrap().push_back(result);
    }

    /// Handle onto the dispatch log, for at-most-once assertions.
    pub fn dispatches(&self) -> Arc<Mutex<Vec<Value>>> {
        Arc::clone(&self.dispatches)
    }
}

#[async_trait::async_trait]
impl Tool for ScriptedTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "scripted sim tool"
    }

    fn parameters_schema(&self) -> Value {
        // `cwd`/`path` declare `format: path` so sim tests exercise the
        // declared-path-only `${workspace}` substitution; every other
        // property is deliberately un-annotated (passed verbatim).
        json!({
            "type": "object",
            "properties": {
                "cwd":  { "type": "string", "format": "path" },
                "path": { "type": "string", "format": "path" },
                "step": { "type": "string" },
                "content": { "type": "string" }
            }
        })
    }

    async fn execute(
        &self,
        _ctx: &ToolContext<'_>,
        params: Value,
    ) -> Result<ToolResult, ToolError> {
        let ordinal = {
            let mut dispatches = self.dispatches.lock().unwrap();
            dispatches.push(params);
            dispatches.len() - 1
        };
        let samples = self
            .sampling
            .lock()
            .unwrap()
            .on_dispatch
            .get(&ordinal)
            .copied()
            .unwrap_or(0);
        for _ in 0..samples {
            let outcome = self.sample().await;
            self.sampling.lock().unwrap().outcomes.push(outcome);
        }
        Ok(self
            .outputs
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| ToolResult::ok("sim-ok")))
    }
}

/// One hermetic invocation world: real runner, doubled platform.
pub struct SimWorld {
    pub clock: Arc<SimClock>,
    pub sink: Arc<RecordingSink>,
    pub tool: Arc<ScriptedTool>,
    store: Arc<WorkerStore>,
    agent: Agent,
    // Arc'd for the same reason as production: `run_many` spawns N
    // concurrent invocations through the one shared runner.
    runner: Arc<ReducerRunner>,
    // The `${workspace}` binding, if any — the fresh-binary resume path
    // re-wires it so re-association is exercised across the handoff.
    workspace: Option<Arc<dyn crate::worker::workspace::WorkspaceProvider>>,
    // Keeps the store directory alive for the world's lifetime.
    _store_dir: TempDir,
}

/// The tool name every [`SimWorld`] agent declares.
pub const SIM_TOOL: &str = "sim_tool";

/// The agent every [`SimWorld`] runs, before a constructor adds to it.
fn sim_agent(budget: f64) -> crate::agent::AgentBuilder {
    Agent::builder()
        .id("sim-agent")
        .model("claude-sim")
        .system_prompt("You are the sim agent.")
        .tools([SIM_TOOL])
        .budget(budget)
}

impl SimWorld {
    /// Build a world with the given entropy seed and per-invocation
    /// budget. The agent declares one scripted tool ([`SIM_TOOL`]).
    /// Costs are zero (empty pricing table) — budget never trips.
    pub async fn new(seed: u64, budget: f64) -> Self {
        Self::with_pricing(seed, budget, Arc::new(PricingTable::empty())).await
    }

    /// Build a world with a `${workspace}` binding (parallel-workers
    /// Phase 0): zero-cost pricing, the given provider wired into the
    /// runner.
    pub async fn with_workspace(
        seed: u64,
        budget: f64,
        workspace: Arc<dyn crate::worker::workspace::WorkspaceProvider>,
    ) -> Self {
        Self::build(
            seed,
            budget,
            Arc::new(PricingTable::empty()),
            Some(workspace),
            None,
        )
        .await
    }

    /// Build a world with real pricing, for the budget properties
    /// (reducer verification, slice 6).
    pub async fn with_pricing(seed: u64, budget: f64, pricing: Arc<PricingTable>) -> Self {
        Self::build(seed, budget, pricing, None, None).await
    }

    /// Build a world whose agent is granted sampling for
    /// [`SIM_SAMPLING_SERVER`] (#824), so a [`ScriptedTool`] set to
    /// sample is serviced by [`run_with_sampling`](Self::run_with_sampling).
    pub async fn with_sampling(seed: u64, budget: f64, pricing: Arc<PricingTable>) -> Self {
        let grant = crate::agent::SamplingGrant {
            servers: vec![SIM_SAMPLING_SERVER.to_string()],
            max_cost: None,
        };
        Self::build(seed, budget, pricing, None, Some(grant)).await
    }

    /// Build a world whose agent is capped at `max_iterations` model
    /// turns, so the harness itself ends the run with
    /// `NextAction::Failed` (`MaxIterations`) on the turn that reaches
    /// the cap: a `failed` the reducer decides (#946), not one a
    /// mid-step failure site publishes.
    pub async fn with_max_iterations(seed: u64, budget: f64, max_iterations: u32) -> Self {
        let mut world = Self::new(seed, budget).await;
        world.agent = sim_agent(budget)
            .max_iterations(max_iterations)
            .build()
            .expect("sim agent");
        world
    }

    async fn build(
        seed: u64,
        budget: f64,
        pricing: Arc<PricingTable>,
        workspace: Option<Arc<dyn crate::worker::workspace::WorkspaceProvider>>,
        sampling: Option<crate::agent::SamplingGrant>,
    ) -> Self {
        let clock = Arc::new(SimClock::new(seed));
        let sink = Arc::new(RecordingSink::new());
        let tool = Arc::new(ScriptedTool::new(SIM_TOOL));

        let mut registry = ToolRegistry::new();
        registry.register_fixture(Arc::clone(&tool) as Arc<dyn Tool>);

        let store_dir = TempDir::new().expect("sim store dir");
        let store = Arc::new(
            WorkerStore::open(&store_dir.path().join("sim.db"))
                .await
                .expect("sim worker store"),
        );

        let agent = sim_agent(budget);
        let agent = match sampling {
            Some(grant) => agent.sampling_grant(grant),
            None => agent,
        }
        .build()
        .expect("sim agent");

        let runner = Arc::new(Self::build_runner(
            &clock,
            &sink,
            &registry,
            &store,
            pricing,
            workspace.clone(),
        ));

        Self {
            clock,
            sink,
            tool,
            store,
            agent,
            runner,
            workspace,
            _store_dir: store_dir,
        }
    }

    fn build_runner(
        clock: &Arc<SimClock>,
        sink: &Arc<RecordingSink>,
        registry: &ToolRegistry,
        store: &Arc<WorkerStore>,
        pricing: Arc<PricingTable>,
        workspace: Option<Arc<dyn crate::worker::workspace::WorkspaceProvider>>,
    ) -> ReducerRunner {
        ReducerRunner::new(
            Arc::new(
                ReducerContext::builder()
                    .tools(Arc::new(registry.clone()))
                    .build(),
            ),
            Arc::new(
                RunnerConfig::builder()
                    .event_sink(Arc::clone(sink) as Arc<dyn EventSink>)
                    .clock(Arc::clone(clock) as Arc<dyn Clock>)
                    .pricing(pricing)
                    .store(Arc::clone(store))
                    .worker_id(WorkerId::new("sim-worker").expect("worker id"))
                    .workspace(workspace)
                    .build(),
            ),
            crate::worker::reducer::Harness::new(),
        )
    }

    /// Generate a realistic current-schema WAL for migration tests: one
    /// completed invocation, one crashed mid-flight at the tool-span
    /// boundary (left in-flight, not resumed), and one budget-failed —
    /// the three shapes #44 names. The world must be built with
    /// [`migration_fixture_pricing`] and [`MIGRATION_FIXTURE_BUDGET`];
    /// under zero-cost pricing the third run would complete instead of
    /// tripping the budget (the assertion below catches that loudly).
    #[cfg(test)]
    pub(crate) async fn populate_for_migration_test(&self) -> MigrationFixture {
        use crate::events::{MessageToolCall, StopReason, TokenUsage, ToolCallId};
        use crate::llm::ChatResponse;

        // Every turn costs $1.00 under `migration_fixture_pricing`
        // (100 input tokens at $10k per million).
        fn turn(call_id: &str, tool_name: &str, parameters: Value) -> ChatResponse {
            ChatResponse {
                parts: crate::events::assistant_parts(
                    None,
                    vec![MessageToolCall {
                        tool_call_id: ToolCallId::new(call_id).unwrap(),
                        tool_name: tool_name.to_string(),
                        parameters,
                    }],
                ),
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage {
                    input_tokens: 100,
                    output_tokens: 10,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    cache_write_5m_tokens: None,
                    cache_write_1h_tokens: None,
                    reasoning_tokens: None,
                },
                reported_cost_usd: None,
            }
        }
        let last_triggered = |sink: &RecordingSink| {
            sink.events()
                .iter()
                .rfind(|e| matches!(e.payload, EventPayload::Triggered(_)))
                .map(|e| e.envelope.invocation_id.to_string())
                .expect("no triggered event captured")
        };

        // Shape 1 — completed: one tool span, then a reported outcome
        // ($2.00 total, under budget).
        let llm = FixtureClient::new();
        llm.push_response(turn(
            "migration-call",
            SIM_TOOL,
            json!({"fixture": "migration"}),
        ));
        llm.push_response(turn(
            "report-outcome",
            crate::tools::REPORT_OUTCOME_CANONICAL_NAME,
            json!({"status": "success", "summary": "migration fixture"}),
        ));
        let outcome = self.run(&llm).await.expect("completed fixture");
        assert!(
            matches!(outcome, InvocationOutcome::Completed { .. }),
            "completed fixture ended as {outcome:?}"
        );
        let completed = last_triggered(&self.sink);

        // Shape 2 — crashed at the tool-span boundary: per-invocation
        // publish 4 is the tool request (0 triggered, then 3 per span),
        // so the LLM span's WAL rows are complete and the invocation
        // stays in-flight. Deliberately not resumed.
        let llm = FixtureClient::new();
        llm.push_response(turn("crash-call", SIM_TOOL, json!({"fixture": "crash"})));
        self.sink.fail_publish_at_invocation_count(4);
        let err = self.run(&llm).await.expect_err("crash fixture must fail");
        assert!(
            matches!(err, ExecutorError::Bus(_)),
            "expected the injected publish fault, got {err:?}"
        );
        self.sink.clear_fault();
        let crashed = last_triggered(&self.sink);

        // Shape 3 — budget-failed: $1.00 tool turns cross the $2.50
        // budget on the third call (the fourth response goes unused).
        let llm = FixtureClient::new();
        for i in 0..4 {
            llm.push_response(turn(
                &format!("budget-{i}"),
                SIM_TOOL,
                json!({"fixture": "budget"}),
            ));
        }
        let outcome = self.run(&llm).await.expect("budget fixture outcome");
        assert!(
            matches!(outcome, InvocationOutcome::BudgetExceeded { .. }),
            "budget fixture ended as {outcome:?} — was the world built with migration_fixture_pricing?"
        );
        let budget_failed = last_triggered(&self.sink);

        MigrationFixture {
            completed,
            crashed,
            budget_failed,
        }
    }

    /// Path to the generated worker database, for schema down-projection tests.
    #[cfg(test)]
    pub(crate) fn worker_db_path(&self) -> std::path::PathBuf {
        self._store_dir.path().join("sim.db")
    }

    /// Run one invocation against a scripted LLM.
    pub async fn run(&self, llm: &FixtureClient) -> Result<InvocationOutcome, ExecutorError> {
        self.runner
            .run(
                &self.agent,
                llm,
                TriggerSource::Manual,
                None,
                json!("sim-go"),
            )
            .await
    }

    /// Run one invocation whose tool calls are serviced for sampling on
    /// `sampling` (from [`ScriptedTool::sampling_channel`]), the way a
    /// live run services a granted MCP server (ADR-0018).
    pub async fn run_with_sampling(
        &self,
        llm: &FixtureClient,
        sampling: crate::worker::reducer::runner::SamplingChannel,
    ) -> Result<InvocationOutcome, ExecutorError> {
        self.runner
            .run_with_server_requests(
                &self.agent,
                llm,
                TriggerSource::Manual,
                None,
                json!("sim-go"),
                Some(sampling),
            )
            .await
    }

    /// Resume the single in-flight invocation after a crash, with a
    /// fresh LLM script for the remaining turns. Clears any injected
    /// sink fault first — the crash is over.
    pub async fn resume(&self, llm: &FixtureClient) -> Result<InvocationOutcome, ExecutorError> {
        self.sink.clear_fault();
        let in_flight = self
            .store
            .find_in_flight_invocations()
            .await
            .expect("query in-flight");
        assert_eq!(
            in_flight.len(),
            1,
            "expected exactly one crashed invocation"
        );
        let invocation_id = in_flight[0]
            .invocation_id
            .parse()
            .expect("invocation id parses");
        self.runner.resume(&self.agent, llm, invocation_id).await
    }

    /// Resume the single in-flight invocation on a **fresh runner** —
    /// the next-binary handoff a graceful drain relies on (ADR-0027).
    /// A `DrainSignal` is monotonic, so resuming on the original runner
    /// (whose flag is still set) would re-suspend immediately with no
    /// progress; the new runner starts `Running` over the same
    /// store/sink/clock. Clears any drain arming first — the drain is
    /// over.
    pub async fn resume_on_fresh_binary(
        &self,
        llm: &FixtureClient,
    ) -> Result<InvocationOutcome, ExecutorError> {
        self.sink.clear_drain();
        let mut registry = ToolRegistry::new();
        registry.register_fixture(Arc::clone(&self.tool) as Arc<dyn Tool>);
        let fresh = Self::build_runner(
            &self.clock,
            &self.sink,
            &registry,
            &self.store,
            Arc::new(PricingTable::empty()),
            self.workspace.clone(),
        );
        let in_flight = self
            .store
            .find_in_flight_invocations()
            .await
            .expect("query in-flight");
        assert_eq!(
            in_flight.len(),
            1,
            "expected exactly one suspended invocation"
        );
        let invocation_id = in_flight[0]
            .invocation_id
            .parse()
            .expect("invocation id parses");
        fresh.resume(&self.agent, llm, invocation_id).await
    }

    /// Run N invocations **concurrently** through the one shared
    /// runner (parallel-workers Phase 2), each with its own scripted
    /// LLM, its own entropy stream (scoped by ordinal — see
    /// [`SIM_INVOCATION_ORDINAL`]), and a trigger payload
    /// `{"sim": ordinal}` so tests can map invocation ids back to
    /// scripts through the `Triggered` event. Returns outcomes in
    /// ordinal order.
    pub async fn run_many(
        &self,
        scripts: Vec<FixtureClient>,
    ) -> Vec<Result<InvocationOutcome, ExecutorError>> {
        let mut set = tokio::task::JoinSet::new();
        for (ordinal, llm) in scripts.into_iter().enumerate() {
            let runner = Arc::clone(&self.runner);
            let agent = self.agent.clone();
            set.spawn(SIM_INVOCATION_ORDINAL.scope(ordinal, async move {
                let outcome = runner
                    .run(
                        &agent,
                        &llm,
                        TriggerSource::Manual,
                        None,
                        json!({"sim": ordinal}),
                    )
                    .await;
                (ordinal, outcome)
            }));
        }
        let mut outcomes: Vec<Option<Result<InvocationOutcome, ExecutorError>>> = Vec::new();
        while let Some(joined) = set.join_next().await {
            let (ordinal, outcome) = joined.expect("sim invocation task panicked");
            if outcomes.len() <= ordinal {
                outcomes.resize_with(ordinal + 1, || None);
            }
            outcomes[ordinal] = Some(outcome);
        }
        outcomes
            .into_iter()
            .map(|o| o.expect("every ordinal reports an outcome"))
            .collect()
    }

    /// Resume **every** in-flight invocation concurrently on a fresh
    /// runner — the next-binary handoff with N suspended (plan §3).
    /// `scripts` maps invocation id → continuation script. Clears any
    /// armed drain/fault first. Returns `(invocation_id, outcome)`
    /// pairs, one per in-flight invocation.
    pub async fn resume_all_on_fresh_binary(
        &self,
        mut scripts: std::collections::HashMap<uuid::Uuid, FixtureClient>,
    ) -> Vec<(uuid::Uuid, Result<InvocationOutcome, ExecutorError>)> {
        self.sink.clear_drain();
        self.sink.clear_fault();
        let mut registry = ToolRegistry::new();
        registry.register_fixture(Arc::clone(&self.tool) as Arc<dyn Tool>);
        let fresh = Arc::new(Self::build_runner(
            &self.clock,
            &self.sink,
            &registry,
            &self.store,
            Arc::new(PricingTable::empty()),
            self.workspace.clone(),
        ));
        let mut in_flight: Vec<uuid::Uuid> = self
            .store
            .find_in_flight_invocations()
            .await
            .expect("query in-flight")
            .iter()
            .map(|row| row.invocation_id.parse().expect("invocation id parses"))
            .collect();
        // Deterministic resume order (and ordinal scoping) regardless
        // of map iteration order.
        in_flight.sort();

        let mut set = tokio::task::JoinSet::new();
        for (ordinal, invocation_id) in in_flight.into_iter().enumerate() {
            let llm = scripts
                .remove(&invocation_id)
                .unwrap_or_else(|| panic!("no continuation script for {invocation_id}"));
            let runner = Arc::clone(&fresh);
            let agent = self.agent.clone();
            set.spawn(SIM_INVOCATION_ORDINAL.scope(ordinal, async move {
                let outcome = runner.resume(&agent, &llm, invocation_id).await;
                (invocation_id, outcome)
            }));
        }
        let mut results = Vec::new();
        while let Some(joined) = set.join_next().await {
            results.push(joined.expect("sim resume task panicked"));
        }
        results.sort_by_key(|(id, _)| *id);
        results
    }

    /// The invocation id of the (single) trace captured so far.
    pub fn invocation_id(&self) -> uuid::Uuid {
        let events = self.sink.events();
        events
            .iter()
            .find(|e| matches!(e.payload, EventPayload::Triggered(_)))
            .map(|e| e.envelope.invocation_id)
            .expect("no triggered event captured yet")
    }
}

/// Invocation ids for the three WAL shapes written by
/// [`SimWorld::populate_for_migration_test`].
#[cfg(test)]
pub(crate) struct MigrationFixture {
    pub(crate) completed: String,
    pub(crate) crashed: String,
    pub(crate) budget_failed: String,
}

/// The per-invocation budget under which the migration fixture's third
/// run trips the post-call budget check ($1.00/turn, crossed on turn 3)
/// while the completed run ($2.00) stays under it.
#[cfg(test)]
pub(crate) const MIGRATION_FIXTURE_BUDGET: f64 = 2.5;

/// Pricing that makes each migration-fixture turn cost exactly $1.00
/// (100 input tokens at $10k per million, output free). Pair with
/// [`MIGRATION_FIXTURE_BUDGET`] via [`SimWorld::with_pricing`].
#[cfg(test)]
pub(crate) fn migration_fixture_pricing() -> Arc<PricingTable> {
    let mut entries = std::collections::HashMap::new();
    entries.insert(
        "claude-sim".to_string(),
        crate::pricing::ModelPricing {
            input_per_million: 10_000.0,
            output_per_million: 0.0,
            cache_read_per_million: None,
            cache_write_per_million: None,
            cache_write_1h_per_million: None,
        },
    );
    Arc::new(PricingTable::from_map(entries))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{MessageToolCall, StopReason, TokenUsage, ToolCallId};
    use crate::llm::ChatResponse;
    use crate::test_support::oracle;

    pub(super) fn sim_tool_call(call_id: &str) -> ChatResponse {
        sim_tool_call_with(call_id, json!({"step": call_id}))
    }

    /// The model that scripted turns claim to come from. Reasoning is
    /// model-tied, so a part tagged with anything else would be stripped
    /// on the way out and the fixtures would silently stop exercising
    /// the round trip.
    pub(super) const SIM_MODEL: &str = "claude-sim";

    /// A reasoning part for a scripted turn, so the verification net
    /// carries one.
    ///
    /// Reasoning is what #437 exists to preserve, and it round-trips
    /// through the WAL as JSON inside the reducer's state blob — so
    /// whether it survives a crash, a resume, or a replay is a question
    /// only this net can answer. Putting it in the workhorse fixture
    /// means resume-equivalence, the crash DST and the soak all exercise
    /// it, rather than a separate test asserting it once in isolation.
    fn sim_reasoning(call_id: &str) -> crate::events::AssistantPart {
        crate::events::AssistantPart::Reasoning(crate::events::Reasoning {
            model: SIM_MODEL.to_string(),
            content: crate::events::ReasoningContent::Plain {
                text: format!("deciding to run step {call_id}"),
            },
        })
    }

    pub(super) fn sim_tool_call_with(call_id: &str, parameters: Value) -> ChatResponse {
        let mut parts = vec![sim_reasoning(call_id)];
        parts.extend(crate::events::assistant_parts(
            None,
            vec![MessageToolCall {
                tool_call_id: ToolCallId::new(call_id).unwrap(),
                tool_name: SIM_TOOL.to_string(),
                parameters,
            }],
        ));
        ChatResponse {
            parts,
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage {
                input_tokens: 100,
                output_tokens: 10,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                cache_write_5m_tokens: None,
                cache_write_1h_tokens: None,
                reasoning_tokens: None,
            },
            reported_cost_usd: None,
        }
    }

    pub(super) fn end_turn(text: &str) -> ChatResponse {
        ChatResponse {
            parts: crate::events::assistant_parts(
                None,
                vec![MessageToolCall {
                    tool_call_id: ToolCallId::new("report-outcome").unwrap(),
                    tool_name: crate::tools::REPORT_OUTCOME_CANONICAL_NAME.to_string(),
                    parameters: json!({"status": "success", "summary": text}),
                }],
            ),
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage {
                input_tokens: 120,
                output_tokens: 8,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                cache_write_5m_tokens: None,
                cache_write_1h_tokens: None,
                reasoning_tokens: None,
            },
            reported_cost_usd: None,
        }
    }

    /// A single model turn that emits `ids.len()` tool calls. With more
    /// than one the harness answers with `CallToolsParallel`, driving
    /// the parallel-batch path — and, once persisted, its resume/replay.
    pub(super) fn sim_tool_calls(ids: &[&str]) -> ChatResponse {
        ChatResponse {
            parts: crate::events::assistant_parts(
                None,
                ids.iter()
                    .map(|id| MessageToolCall {
                        tool_call_id: ToolCallId::new(*id).unwrap(),
                        tool_name: SIM_TOOL.to_string(),
                        parameters: json!({ "step": id }),
                    })
                    .collect(),
            ),
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage {
                input_tokens: 100,
                output_tokens: 10,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                cache_write_5m_tokens: None,
                cache_write_1h_tokens: None,
                reasoning_tokens: None,
            },
            reported_cost_usd: None,
        }
    }

    /// A single model turn that emits *two* tool calls.
    pub(super) fn sim_two_tool_calls(first: &str, second: &str) -> ChatResponse {
        sim_tool_calls(&[first, second])
    }

    fn kinds(events: &[Event]) -> Vec<&'static str> {
        events
            .iter()
            .map(crate::test_support::events::event_kind)
            .collect()
    }

    /// The whole loop — trigger, two LLM turns, one tool span,
    /// terminal, archived — runs with no NATS, no network, no wall
    /// clock, and satisfies the slice-1 oracle.
    #[tokio::test]
    async fn scripted_run_is_hermetic_and_canonical() {
        let world = SimWorld::new(42, 5.0).await;
        let llm = FixtureClient::new();
        llm.push_response(sim_tool_call("c1"));
        llm.push_response(end_turn("done"));

        let outcome = world.run(&llm).await.expect("sim run");
        assert!(
            matches!(outcome, InvocationOutcome::Completed { .. }),
            "got {outcome:?}"
        );

        oracle::assert_valid_trace(&world.sink.events());
        assert_eq!(
            world.tool.dispatches().lock().unwrap().len(),
            1,
            "scripted tool must run exactly once"
        );
    }

    /// Same seed, same scripts → same observable trace: event kinds,
    /// tool dispatch parameters, and the final persisted state blob
    /// (extracted from the archived event) are all identical.
    #[tokio::test]
    async fn same_seed_produces_the_same_trace() {
        async fn run_world() -> (Vec<&'static str>, Vec<Value>, Vec<u8>) {
            let world = SimWorld::new(7, 5.0).await;
            let llm = FixtureClient::new();
            llm.push_response(sim_tool_call("c1"));
            llm.push_response(sim_tool_call("c2"));
            llm.push_response(end_turn("done"));
            world.run(&llm).await.expect("sim run");

            let events = world.sink.events();
            let blob = events
                .iter()
                .find_map(|e| match &e.payload {
                    EventPayload::InvocationArchived(p) => Some(p.final_state_blob.clone()),
                    _ => None,
                })
                .expect("archived event");
            let dispatches = world.tool.dispatches().lock().unwrap().clone();
            (kinds(&events), dispatches, blob)
        }

        let (kinds_a, dispatches_a, blob_a) = run_world().await;
        let (kinds_b, dispatches_b, blob_b) = run_world().await;
        assert_eq!(kinds_a, kinds_b);
        assert_eq!(dispatches_a, dispatches_b);
        assert_eq!(blob_a, blob_b, "final reducer state must be deterministic");
    }

    /// Phase 0 of the parallel-workers plan: with a workspace provider
    /// wired, `${workspace}` is substituted in the tool call's
    /// *declared path parameters only* (before the intent is
    /// persisted); non-path parameters — file contents, arbitrary
    /// strings — pass through **verbatim**, because silently rewriting
    /// agent output is undebuggable. The binding lands in the state
    /// row's `workspace_ref` so recovery can re-associate, and the
    /// step-0 preamble tells the agent where `${workspace}` points.
    #[tokio::test]
    async fn workspace_binding_substitutes_path_params_only_and_persists_ref() {
        let ws_dir = tempfile::tempdir().expect("workspace dir");
        let ws_path = ws_dir.path().to_path_buf();
        let provider = Arc::new(crate::worker::workspace::StaticWorkspace::new(
            ws_path.clone(),
        ));
        let world = SimWorld::with_workspace(7, 5.0, provider).await;

        let llm = FixtureClient::new();
        llm.push_response(sim_tool_call_with(
            "c1",
            json!({
                "cwd": "${workspace}",
                "path": "${workspace}/notes.md",
                "content": "I am writing ${workspace} into a file",
                "step": "echo ${workspace}"
            }),
        ));
        llm.push_response(end_turn("done"));
        let outcome = world.run(&llm).await.expect("sim run");
        assert!(matches!(outcome, InvocationOutcome::Completed { .. }));

        let dispatches = world.tool.dispatches().lock().unwrap().clone();
        let ws = ws_path.to_string_lossy();
        assert_eq!(dispatches[0]["cwd"], json!(ws));
        assert_eq!(dispatches[0]["path"], json!(format!("{ws}/notes.md")));
        assert_eq!(
            dispatches[0]["content"],
            json!("I am writing ${workspace} into a file"),
            "non-path parameters must never be rewritten"
        );
        assert_eq!(
            dispatches[0]["step"],
            json!("echo ${workspace}"),
            "non-path parameters must never be rewritten"
        );

        let row = world
            .store
            .get_invocation_state(&world.invocation_id().to_string())
            .await
            .expect("state row query")
            .expect("state row");
        assert_eq!(
            row.workspace_ref.as_deref(),
            Some(ws.as_ref()),
            "the workspace binding must be persisted for resume re-association"
        );

        // The step-0 preamble tells the agent authoritatively where
        // `${workspace}` points — first user message of the first
        // request, ahead of the trigger payload.
        let requests = llm.requests();
        let first_user = requests[0]
            .messages
            .iter()
            .find(|m| matches!(m, crate::events::Message::User { .. }))
            .expect("a user message");
        let preamble = first_user.text().unwrap_or_default();
        assert!(
            preamble.contains(ws.as_ref()) && preamble.contains("${workspace}"),
            "preamble must name the real path and the token; got: {preamble}"
        );
    }

    /// Issue #116: a terminal LLM failure emits a `failed` event and
    /// marks the row terminal, yet surfaces as `Err(Llm)` — the reclaim
    /// decision must consult the WAL row, not the error variant, so the
    /// workspace is released (the 2026-07-11 credit-exhaustion storm
    /// orphaned one workspace per failed retry).
    #[tokio::test]
    async fn terminal_llm_failure_reclaims_workspace() {
        let root = tempfile::tempdir().expect("workspace root");
        let provider = Arc::new(crate::worker::workspace::PerInvocationWorkspace::new(
            root.path().to_path_buf(),
        ));
        let world = SimWorld::with_workspace(23, 5.0, provider).await;

        let llm = FixtureClient::new();
        llm.push_error(crate::llm::LlmError::RequestFailed(
            "credit balance too low".to_string(),
        ));
        let outcome = world.run(&llm).await;
        assert!(
            matches!(outcome, Err(ExecutorError::Llm(_))),
            "expected an LLM executor error, got {outcome:?}"
        );

        let id = world.invocation_id();
        let row = world
            .store
            .get_invocation_state(&id.to_string())
            .await
            .expect("state row query")
            .expect("state row");
        assert!(
            row.terminal_at.is_some(),
            "the failed invocation's row must be terminal"
        );
        let ws = row.workspace_ref.expect("workspace_ref persisted");
        assert!(
            !std::path::Path::new(&ws).exists(),
            "a terminal failure must reclaim its workspace"
        );
    }

    /// The keep side of #116's rule: a crash that leaves the row
    /// in-flight (recoverable) must keep the workspace for resume.
    #[tokio::test]
    async fn recoverable_crash_keeps_workspace() {
        let root = tempfile::tempdir().expect("workspace root");
        let provider = Arc::new(crate::worker::workspace::PerInvocationWorkspace::new(
            root.path().to_path_buf(),
        ));
        let world = SimWorld::with_workspace(29, 5.0, provider).await;

        // Crash at the llm.response publish — the row exists and is
        // non-terminal, exactly the state recovery resumes from.
        world.sink.fail_publish_at(3);
        let llm = FixtureClient::new();
        llm.push_response(sim_tool_call("c1"));
        let outcome = world.run(&llm).await;
        assert!(outcome.is_err(), "the injected publish fault must surface");

        let id = world.invocation_id();
        let row = world
            .store
            .get_invocation_state(&id.to_string())
            .await
            .expect("state row query")
            .expect("state row");
        assert!(row.terminal_at.is_none(), "row must still be in flight");
        let ws = row.workspace_ref.expect("workspace_ref persisted");
        assert!(
            std::path::Path::new(&ws).exists(),
            "a recoverable crash must keep the workspace for resume"
        );
    }

    /// The no-row side of #116's rule: a failure before anything
    /// durable exists (the `triggered` publish itself faults) leaves
    /// no row — the trigger redelivers into a *fresh* workspace, so
    /// this one is garbage and must be reclaimed.
    #[tokio::test]
    async fn pre_wal_failure_reclaims_workspace() {
        let root = tempfile::tempdir().expect("workspace root");
        let provider = Arc::new(crate::worker::workspace::PerInvocationWorkspace::new(
            root.path().to_path_buf(),
        ));
        let world = SimWorld::with_workspace(31, 5.0, provider).await;

        // Publish index 0 is the `triggered` event — nothing durable
        // lands.
        world.sink.fail_publish_at(0);
        let llm = FixtureClient::new();
        llm.push_response(end_turn("never reached"));
        let outcome = world.run(&llm).await;
        assert!(outcome.is_err(), "the injected publish fault must surface");

        let orphans: Vec<_> = std::fs::read_dir(root.path())
            .expect("workspace root readable")
            .flatten()
            .collect();
        assert!(
            orphans.is_empty(),
            "a pre-WAL failure must not leave an orphaned workspace: {orphans:?}"
        );
    }

    /// Crash at the `llm.response` publish (the LLM's WAL row is
    /// already completed), then resume: recovery replays the stored
    /// result, the tool executes exactly once across both attempts,
    /// and the invocation completes.
    #[tokio::test]
    async fn crash_at_publish_then_resume_completes_with_at_most_once_tools() {
        let world = SimWorld::new(9, 5.0).await;

        // Publishes: 0 triggered, 1 llm.request, 2 llm.dispatched,
        // 3 llm.response ← fault here.
        world.sink.fail_publish_at(3);
        let llm = FixtureClient::new();
        llm.push_response(sim_tool_call("c1"));

        let err = world.run(&llm).await.expect_err("must crash at publish");
        assert!(
            matches!(err, ExecutorError::Bus(_)),
            "expected the injected publish fault, got {err:?}"
        );
        assert_eq!(
            world.tool.dispatches().lock().unwrap().len(),
            0,
            "crash happened before the tool span began"
        );

        // Resume with the remaining script: the turn-1 response is
        // replayed from the WAL (no LLM call), the tool runs, and
        // turn 2 ends the invocation.
        let resume_llm = FixtureClient::new();
        resume_llm.push_response(end_turn("after-resume"));
        let outcome = world.resume(&resume_llm).await.expect("resume");
        assert!(
            matches!(outcome, InvocationOutcome::Completed { .. }),
            "got {outcome:?}"
        );

        assert_eq!(
            world.tool.dispatches().lock().unwrap().len(),
            1,
            "the tool must run exactly once across crash and resume"
        );

        // The invocation is terminal in the WAL.
        let in_flight = world
            .store
            .find_in_flight_invocations()
            .await
            .expect("query");
        assert!(in_flight.is_empty(), "no invocation left in flight");
    }

    /// Regression (durable-execution replay): a model turn that fires
    /// **parallel** tool calls must survive suspend + resume. Recovery
    /// records one `tool_dispatch` row per call, but the harness answers
    /// the turn with a single `CallToolsParallel` / `ParallelToolResults`.
    /// Replaying the rows individually desynced the reducer — it consumed
    /// the first result, returned to `AwaitingModel`, then rejected the
    /// second ("expected ModelResult after CallModel, got ToolResult") —
    /// so *any* invocation that batched tool calls was unrecoverable and
    /// boot-looped forever on each restart.
    #[tokio::test]
    async fn parallel_tool_batch_survives_suspend_and_resume() {
        let world = SimWorld::new(11, 5.0).await;
        world.tool.push_output(ToolResult::ok("out-a"));
        world.tool.push_output(ToolResult::ok("out-b"));

        // Turn 0 fires two tool calls; turn 1 ends. Crash at turn 1's
        // first publish (publish 10): triggered(0) + llm turn 0 (1-3) +
        // tool c0a (4-6) + tool c0b (7-9). Both tool results are durable
        // by then, so resume must *replay* the batch, not re-run it.
        let llm = FixtureClient::new();
        llm.push_response(sim_two_tool_calls("c0a", "c0b"));
        llm.push_response(end_turn("done"));
        world.sink.fail_publish_at(10);

        let err = world
            .run(&llm)
            .await
            .expect_err("must crash after the parallel batch is recorded");
        assert!(
            matches!(err, ExecutorError::Bus(_)),
            "expected the injected publish fault, got {err:?}"
        );
        assert_eq!(
            world.tool.dispatches().lock().unwrap().len(),
            2,
            "both parallel tools ran before the crash"
        );

        // Resume drives the same `runner.resume` replay path a
        // fresh-binary handoff uses. Before the fix this returned Err at
        // the second tool result ("expected ModelResult after
        // CallModel"); now the batch replays as one `ParallelToolResults`
        // and the invocation completes.
        let resume_llm = FixtureClient::new();
        resume_llm.push_response(end_turn("done"));
        let outcome = world
            .resume(&resume_llm)
            .await
            .expect("resume must replay the parallel tool batch");
        assert!(
            matches!(outcome, InvocationOutcome::Completed { .. }),
            "got {outcome:?}"
        );

        // Tools were replayed, not re-run (still 2 total), and nothing
        // is left in flight to boot-loop on the next start.
        assert_eq!(
            world.tool.dispatches().lock().unwrap().len(),
            2,
            "resume replays the recorded tools; it must not re-run them"
        );
        let in_flight = world
            .store
            .find_in_flight_invocations()
            .await
            .expect("query");
        assert!(in_flight.is_empty(), "no zombie invocation left in flight");
    }

    /// #511 at the runner: two calls in one turn go out through the real
    /// `CallToolsParallel` dispatch, and the request for the next turn
    /// carries **one** `tool_results` message with both results, in call
    /// order. The reducer's unit test proves the fold on a hand-built
    /// answer; this proves the live loop feeds the fold what it expects
    /// and that the batched turn is what reaches the client.
    #[tokio::test]
    async fn parallel_tool_results_reach_the_next_request_as_one_turn() {
        let world = SimWorld::new(17, 5.0).await;
        world.tool.push_output(ToolResult::ok("out-a"));
        world.tool.push_output(ToolResult::ok("out-b"));
        let llm = FixtureClient::new();
        llm.push_response(sim_two_tool_calls("c0a", "c0b"));
        llm.push_response(end_turn("done"));

        let outcome = world.run(&llm).await.expect("sim run");
        assert!(
            matches!(outcome, InvocationOutcome::Completed { .. }),
            "got {outcome:?}"
        );
        assert_eq!(
            world.tool.dispatches().lock().unwrap().len(),
            2,
            "both calls ran"
        );

        let requests = llm.requests();
        assert_eq!(requests.len(), 2, "two model turns");
        let tool_turns: Vec<Vec<(&str, &str)>> = requests[1]
            .messages
            .iter()
            .filter_map(|m| match m {
                crate::events::Message::ToolResults { results } => Some(
                    results
                        .iter()
                        .map(|r| (r.tool_call_id.as_str(), r.output.as_str()))
                        .collect(),
                ),
                _ => None,
            })
            .collect();
        assert_eq!(
            tool_turns,
            vec![vec![("c0a", "out-a"), ("c0b", "out-b")]],
            "one tool-results turn answers the two-call turn, in call order"
        );
    }
}

#[cfg(test)]
mod oversized_tool_output;

#[cfg(test)]
mod resume_equivalence {
    //! Slice 4 (claim R4): suspension is structural. For any script
    //! and any span boundary, interrupting at the boundary and
    //! resuming yields the same observational trace, outcome, and
    //! tool dispatches as the uninterrupted run.
    //!
    //! Boundaries are each span's *first publish* (`1 + 3·span` —
    //! `triggered` is publish 0 and every span emits a triple). The
    //! fault lands before the span does externally-visible work, so
    //! the recorded prefix is exactly the completed spans, and resume
    //! re-runs the interrupted span in full: the combined trace must
    //! equal the reference under the observational mask.

    use super::tests::{end_turn, sim_tool_call, sim_tool_calls};
    use super::*;
    use crate::llm::ChatResponse;
    use crate::test_support::oracle::observational_trace;

    /// The LLM script for `turns` tool calls followed by an end turn.
    pub(super) fn script(turns: usize) -> Vec<ChatResponse> {
        let mut responses: Vec<ChatResponse> = (0..turns)
            .map(|k| sim_tool_call(&format!("c{k}")))
            .collect();
        responses.push(end_turn("all-done"));
        responses
    }

    pub(super) fn load_fixture(llm: &FixtureClient, responses: &[ChatResponse]) {
        for r in responses {
            llm.push_response(r.clone());
        }
    }

    pub(super) fn queue_tool_outputs(world: &SimWorld, turns: usize) {
        for k in 0..turns {
            world.tool.push_output(ToolResult::ok(format!("out-{k}")));
        }
    }

    pub(super) struct RunResult {
        pub(super) observed: Vec<Value>,
        pub(super) summary: Option<String>,
        pub(super) dispatches: Vec<Value>,
    }

    pub(super) fn summary_of(outcome: &InvocationOutcome) -> Option<String> {
        match outcome {
            InvocationOutcome::Completed { response, .. } => response.text(),
            other => panic!("expected Completed, got {other:?}"),
        }
    }

    pub(super) async fn run_reference(seed: u64, turns: usize) -> RunResult {
        let world = SimWorld::new(seed, 5.0).await;
        queue_tool_outputs(&world, turns);
        let llm = FixtureClient::new();
        load_fixture(&llm, &script(turns));
        let outcome = world.run(&llm).await.expect("reference run");
        RunResult {
            observed: observational_trace(&world.sink.events()),
            summary: summary_of(&outcome),
            dispatches: world.tool.dispatches().lock().unwrap().clone(),
        }
    }

    async fn run_interrupted(seed: u64, turns: usize, boundary_span: usize) -> RunResult {
        let world = SimWorld::new(seed, 5.0).await;
        queue_tool_outputs(&world, turns);
        let responses = script(turns);

        // Fault at the first publish of the chosen span.
        world.sink.fail_publish_at(1 + 3 * boundary_span);
        let llm = FixtureClient::new();
        load_fixture(&llm, &responses);
        let err = world
            .run(&llm)
            .await
            .expect_err("must crash at the boundary");
        assert!(
            matches!(err, ExecutorError::Bus(_)),
            "expected the injected fault, got {err:?}"
        );

        // Resume with the not-yet-consumed LLM turns: the fixture was
        // read once per *completed* LLM span, i.e. (span + 1) / 2.
        let consumed = boundary_span.div_ceil(2);
        let resume_llm = FixtureClient::new();
        load_fixture(&resume_llm, &responses[consumed..]);
        let outcome = world.resume(&resume_llm).await.expect("resume");

        RunResult {
            observed: observational_trace(&world.sink.events()),
            summary: summary_of(&outcome),
            dispatches: world.tool.dispatches().lock().unwrap().clone(),
        }
    }

    pub(super) fn assert_equivalent(reference: &RunResult, resumed: &RunResult, label: &str) {
        for (i, (a, b)) in reference
            .observed
            .iter()
            .zip(resumed.observed.iter())
            .enumerate()
        {
            assert_eq!(a, b, "observational traces diverge at event {i} ({label})");
        }
        assert_eq!(
            reference.observed.len(),
            resumed.observed.len(),
            "trace lengths diverge ({label})"
        );
        assert_eq!(
            reference.summary, resumed.summary,
            "outcome diverges ({label})"
        );
        assert_eq!(
            reference.dispatches, resumed.dispatches,
            "tool dispatches diverge ({label})"
        );
    }

    /// Every boundary of a fixed two-tool-turn script, exhaustively.
    #[tokio::test]
    async fn every_boundary_of_a_fixed_script_is_equivalent() {
        let turns = 2;
        let reference = run_reference(1234, turns).await;
        for boundary in 0..=(2 * turns) {
            let resumed = run_interrupted(1234, turns, boundary).await;
            assert_equivalent(&reference, &resumed, &format!("boundary {boundary}"));
        }
    }

    /// The deferral's own events — the rate-limited call's triple and
    /// the `invocation.deferred` that followed it — are the only thing a
    /// deferred-and-resumed trace may add to the reference.
    fn without_the_deferral(events: Vec<Event>) -> Vec<Event> {
        use crate::events::EventPayload;
        let failed_call = events.iter().find_map(|e| match &e.payload {
            EventPayload::LlmFailure(p) => Some(p.call_id),
            _ => None,
        });
        events
            .into_iter()
            .filter(|e| match &e.payload {
                EventPayload::LlmRequest(p) => Some(p.call_id) != failed_call,
                EventPayload::LlmDispatched(p) => Some(p.call_id) != failed_call,
                EventPayload::LlmFailure(_) | EventPayload::InvocationDeferred(_) => false,
                _ => true,
            })
            .collect()
    }

    /// A 429 wave that the retry layer gave up on, at model call `k`:
    /// the fixture answers `RateLimited` there, the run comes back
    /// `Deferred`, and a resume with the rest of the script continues it.
    async fn run_deferred(seed: u64, turns: usize, deferred_call: usize) -> RunResult {
        let world = SimWorld::new(seed, 5.0).await;
        queue_tool_outputs(&world, turns);
        let responses = script(turns);

        let llm = FixtureClient::new();
        load_fixture(&llm, &responses[..deferred_call]);
        llm.push_error(crate::llm::LlmError::RateLimited {
            model: "sim-model".to_string(),
            retry_after: Some(std::time::Duration::from_secs(300)),
        });
        let outcome = world.run(&llm).await.expect("a deferral is not an error");
        let InvocationOutcome::Deferred { resume_after, .. } = outcome else {
            panic!("expected Deferred at call {deferred_call}, got {outcome:?}");
        };
        assert_eq!(resume_after, std::time::Duration::from_secs(300));
        assert_eq!(
            world.sink.events().len(),
            1 + 3 * deferred_call * 2 + 3 + 1,
            "the deferral adds exactly its triple and the deferred event (call {deferred_call})"
        );

        let resume_llm = FixtureClient::new();
        load_fixture(&resume_llm, &responses[deferred_call..]);
        let outcome = world.resume(&resume_llm).await.expect("resume");
        let events = world.sink.events();

        // The failed call was a round — a model turn that happened — so
        // the rounds across the deferral stay contiguous, one per turn
        // the model was asked, the deferred ask included.
        let rounds: Vec<u64> = events
            .iter()
            .filter_map(|e| match &e.payload {
                crate::events::EventPayload::LlmResponse(p) => Some(p.round),
                crate::events::EventPayload::LlmFailure(p) => Some(p.round),
                _ => None,
            })
            .collect();
        assert_eq!(
            rounds,
            (1..=rounds.len() as u64).collect::<Vec<_>>(),
            "rounds stay contiguous across a deferral (call {deferred_call})"
        );

        RunResult {
            observed: without_rounds(observational_trace(&without_the_deferral(events))),
            summary: summary_of(&outcome),
            dispatches: world.tool.dispatches().lock().unwrap().clone(),
        }
    }

    /// Drop `payload.round` from a projected trace. Because the deferred
    /// ask was a round, every round after it is the reference's plus
    /// one; that shift is asserted in `run_deferred`, and masked here so
    /// everything else can be compared verbatim.
    fn without_rounds(mut observed: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
        for value in &mut observed {
            if let Some(payload) = value.get_mut("payload").and_then(|p| p.as_object_mut()) {
                payload.remove("round");
            }
        }
        observed
    }

    /// #278 in the sim: a rate limit at any model call of a fixed script
    /// defers the run, and the resumed run is observationally the
    /// reference — same events under the mask, same outcome, every tool
    /// run exactly once — plus the deferral's own four events and the
    /// round they cost.
    #[tokio::test]
    async fn a_rate_limit_at_any_model_call_defers_and_resumes_to_the_reference() {
        let turns = 2;
        let reference = run_reference(4321, turns).await;
        let reference = RunResult {
            observed: without_rounds(reference.observed.clone()),
            summary: reference.summary.clone(),
            dispatches: reference.dispatches.clone(),
        };
        for call in 0..=turns {
            let resumed = run_deferred(4321, turns, call).await;
            assert_equivalent(
                &reference,
                &resumed,
                &format!("deferred at model call {call}"),
            );
        }
    }

    /// Resume with a publish fault armed for the resumed run itself.
    /// [`SimWorld::resume`] clears any fault first — the crash it models
    /// is over — so a crash *during* a resume drives the runner directly.
    async fn resume_crashing_at(
        world: &SimWorld,
        llm: &FixtureClient,
        publish_index: usize,
    ) -> Result<InvocationOutcome, ExecutorError> {
        world.sink.fail_publish_at(publish_index);
        world
            .runner
            .resume(&world.agent, llm, world.invocation_id())
            .await
    }

    /// Everything a `failed` event said, for the classifier assertions.
    fn failed_messages(events: &[Event]) -> Vec<String> {
        events
            .iter()
            .filter_map(|e| match &e.payload {
                crate::events::EventPayload::Failed(p) => Some(p.error_message.clone()),
                _ => None,
            })
            .collect()
    }

    /// The deferral's own row is not a lost failure, whatever the state
    /// row's phase says now (#649 review). The sequence: a 429 defers
    /// the run (row A errored, phase `deferred`); the resume crosses a
    /// step boundary (phase `awaiting_model`) and the model then fails
    /// for another reason (row B errored); the daemon crashes before
    /// the run marks its row finished. The next resume must reproduce row
    /// B's failure — not read row A through the overwritten phase and
    /// reproduce the deferral as the failure.
    #[tokio::test]
    async fn a_lost_failure_after_a_deferral_is_reproduced_from_its_own_row() {
        let world = SimWorld::new(4322, 5.0).await;
        queue_tool_outputs(&world, 1);

        // Row A: the 429 the deferral was decided on.
        let llm = FixtureClient::new();
        llm.push_error(crate::llm::LlmError::RateLimited {
            model: "sim-model".to_string(),
            retry_after: Some(std::time::Duration::from_secs(300)),
        });
        let outcome = world.run(&llm).await.expect("a deferral is not an error");
        assert!(
            matches!(outcome, InvocationOutcome::Deferred { .. }),
            "{outcome:?}"
        );

        // Row B: a transport failure on the resumed turn, and the daemon
        // gone before the run marks its row finished. The mark comes
        // before the `failed` is published (issue 1070), so the last
        // publish before it is the call's own `llm.failure`, the third of
        // the resumed chain after its request and dispatched: faulting
        // that one is the crash, with row B written and no terminal. Both
        // rows keep the `llm.failure` they ended in (issue 1108); the
        // reproduction must publish B's, the one lost, and not A's, which
        // went out with its deferral.
        let published = world.sink.events().len();
        let resume_llm = FixtureClient::new();
        resume_llm.push_error(crate::llm::LlmError::RequestFailed(
            "sim: provider gave up".to_string(),
        ));
        let err = resume_crashing_at(&world, &resume_llm, published + 2)
            .await
            .expect_err("the faulted publish before the mark surfaces as the crash");
        assert!(matches!(err, ExecutorError::Bus(_)), "{err:?}");
        assert!(
            failed_messages(&world.sink.events()).is_empty(),
            "the terminal was lost to the crash"
        );
        let lost = world.sink.refused();
        let [lost] = &lost[..] else {
            panic!("one lost publish: {lost:?}");
        };
        assert!(
            matches!(lost.payload, crate::events::EventPayload::LlmFailure(_)),
            "the crash lost row B's llm.failure: {lost:?}"
        );
        let before = world.sink.events().len();

        // The second resume reproduces the failure that was lost — B's.
        let err = world
            .resume(&FixtureClient::new())
            .await
            .expect_err("a lost failure is reproduced, not resumed past");
        // The WAL holds the failure as the retry layer displayed it
        // (`request failed: …`), and a reproduction replays that string.
        let ExecutorError::Llm(crate::llm::LlmError::RequestFailed(message)) = &err else {
            panic!("expected the reproduced failure, got {err:?}");
        };
        assert_eq!(
            message, "request failed: sim: provider gave up",
            "the returned error is row B's"
        );
        let messages = failed_messages(&world.sink.events());
        assert_eq!(messages.len(), 1, "exactly one terminal: {messages:?}");
        assert_eq!(
            messages[0], "request failed: sim: provider gave up (reproduced on resume)",
            "the reproduced failure carries row B's message, not the deferral's"
        );
        let republished: Vec<Event> = world.sink.events()[before..]
            .iter()
            .filter(|e| matches!(e.payload, crate::events::EventPayload::LlmFailure(_)))
            .cloned()
            .collect();
        let [republished] = &republished[..] else {
            panic!("one llm.failure republished: {republished:?}");
        };
        assert_eq!(
            serde_json::to_value(republished).unwrap(),
            serde_json::to_value(lost).unwrap(),
            "the reproduction republishes row B's lost llm.failure, itself"
        );
    }

    /// A deferral followed by real progress and then a crash: the next
    /// resume continues to completion. The deferral's row is still the
    /// first errored row on the WAL, and the state row's phase has long
    /// since moved on from `deferred`; a classifier reading the phase
    /// would turn the healthy run into a phantom "rate limited" failure.
    #[tokio::test]
    async fn a_deferral_followed_by_progress_and_a_crash_resumes_to_completion() {
        let turns = 1;
        let world = SimWorld::new(4323, 5.0).await;
        queue_tool_outputs(&world, turns);
        let responses = script(turns);

        let llm = FixtureClient::new();
        llm.push_error(crate::llm::LlmError::RateLimited {
            model: "sim-model".to_string(),
            retry_after: Some(std::time::Duration::from_secs(300)),
        });
        let outcome = world.run(&llm).await.expect("a deferral is not an error");
        assert!(
            matches!(outcome, InvocationOutcome::Deferred { .. }),
            "{outcome:?}"
        );

        // Resume, make progress (a model turn and its tool), then crash
        // at the next turn's `llm.request` — the seventh publish of the
        // resumed chain: request, dispatched, response, tool call,
        // dispatched, result, request.
        let published = world.sink.events().len();
        let resume_llm = FixtureClient::new();
        load_fixture(&resume_llm, &responses);
        let err = resume_crashing_at(&world, &resume_llm, published + 6)
            .await
            .expect_err("the injected crash");
        assert!(matches!(err, ExecutorError::Bus(_)), "{err:?}");
        assert_eq!(
            world.tool.dispatches().lock().unwrap().len(),
            1,
            "the tool ran once before the crash"
        );

        // The next resume re-issues the interrupted turn and finishes.
        let resume_llm = FixtureClient::new();
        load_fixture(&resume_llm, &responses[turns..]);
        let outcome = world
            .resume(&resume_llm)
            .await
            .expect("no failure is reproduced for a deferral's row");
        assert_eq!(summary_of(&outcome).as_deref(), Some("all-done"));
        assert!(
            failed_messages(&world.sink.events()).is_empty(),
            "no phantom failure: {:?}",
            failed_messages(&world.sink.events())
        );
        assert_eq!(
            world.tool.dispatches().lock().unwrap().len(),
            1,
            "the tool is not re-run on resume"
        );
    }

    /// Two deferrals in a row, then a resume that succeeds: both 429
    /// rows carry the stamp and are skipped, and nothing is reproduced.
    #[tokio::test]
    async fn two_deferrals_then_a_successful_resume_skip_both_rows() {
        let turns = 1;
        let world = SimWorld::new(4324, 5.0).await;
        queue_tool_outputs(&world, turns);
        let rate_limited = || crate::llm::LlmError::RateLimited {
            model: "sim-model".to_string(),
            retry_after: Some(std::time::Duration::from_secs(300)),
        };

        let llm = FixtureClient::new();
        llm.push_error(rate_limited());
        let outcome = world.run(&llm).await.expect("deferred once");
        assert!(matches!(outcome, InvocationOutcome::Deferred { .. }));
        let again = FixtureClient::new();
        again.push_error(rate_limited());
        let outcome = world.resume(&again).await.expect("deferred twice");
        assert!(matches!(outcome, InvocationOutcome::Deferred { .. }));

        let resume_llm = FixtureClient::new();
        load_fixture(&resume_llm, &script(turns));
        let outcome = world.resume(&resume_llm).await.expect("completes");
        assert_eq!(summary_of(&outcome).as_deref(), Some("all-done"));
        assert!(failed_messages(&world.sink.events()).is_empty());

        let rows = world
            .store
            .list_llm_dispatches_for_invocation(&world.invocation_id().to_string())
            .await
            .unwrap();
        let stamped: Vec<bool> = rows
            .iter()
            .filter(|r| r.is_error == Some(true))
            .map(|r| r.deferred_at.is_some())
            .collect();
        assert_eq!(stamped, vec![true, true], "both 429 rows are deferrals");
        assert!(
            rows.iter()
                .filter(|r| r.is_error != Some(true))
                .all(|r| r.deferred_at.is_none()),
            "no other row is"
        );
    }

    // ---- Parallel-turn extension (guards the #103 batched-tool path) ----

    /// A script shaped by per-turn tool-call counts: turn `i` fires
    /// `calls[i]` tool calls — a *parallel* batch when >1 — then a
    /// terminating end turn. Call ids are `c0..` in execution order so
    /// the observational trace pins per-result ordering (an intra-batch
    /// reorder on replay would diverge).
    fn shaped_script(calls: &[usize]) -> Vec<ChatResponse> {
        let mut responses = Vec::new();
        let mut next = 0usize;
        for &k in calls {
            let ids: Vec<String> = (0..k)
                .map(|_| {
                    let id = format!("c{next}");
                    next += 1;
                    id
                })
                .collect();
            let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
            responses.push(sim_tool_calls(&refs));
        }
        responses.push(end_turn("all-done"));
        responses
    }

    /// Span kinds for a shaped script: each turn is one llm span then
    /// `calls[i]` tool spans; the end turn is a final llm span. `true`
    /// = llm span. Counting llm spans before a boundary yields the
    /// number of model responses already consumed at the crash.
    fn span_is_llm(calls: &[usize]) -> Vec<bool> {
        let mut spans = Vec::new();
        for &k in calls {
            spans.push(true);
            spans.extend(std::iter::repeat_n(false, k));
        }
        spans.push(true);
        spans
    }

    async fn run_reference_shaped(seed: u64, calls: &[usize]) -> RunResult {
        let world = SimWorld::new(seed, 5.0).await;
        queue_tool_outputs(&world, calls.iter().sum());
        let llm = FixtureClient::new();
        load_fixture(&llm, &shaped_script(calls));
        let outcome = world.run(&llm).await.expect("reference run");
        RunResult {
            observed: observational_trace(&world.sink.events()),
            summary: summary_of(&outcome),
            dispatches: world.tool.dispatches().lock().unwrap().clone(),
        }
    }

    async fn run_interrupted_shaped(seed: u64, calls: &[usize], boundary_span: usize) -> RunResult {
        let world = SimWorld::new(seed, 5.0).await;
        queue_tool_outputs(&world, calls.iter().sum());
        let responses = shaped_script(calls);

        world.sink.fail_publish_at(1 + 3 * boundary_span);
        let llm = FixtureClient::new();
        load_fixture(&llm, &responses);
        let err = world
            .run(&llm)
            .await
            .expect_err("must crash at the boundary");
        assert!(
            matches!(err, ExecutorError::Bus(_)),
            "expected the injected fault, got {err:?}"
        );

        let consumed = span_is_llm(calls)[..boundary_span]
            .iter()
            .filter(|&&is_llm| is_llm)
            .count();
        let resume_llm = FixtureClient::new();
        load_fixture(&resume_llm, &responses[consumed..]);
        let outcome = world.resume(&resume_llm).await.expect("resume");

        RunResult {
            observed: observational_trace(&world.sink.events()),
            summary: summary_of(&outcome),
            dispatches: world.tool.dispatches().lock().unwrap().clone(),
        }
    }

    /// Every boundary of a fixed script with a parallel batch
    /// (`[1, 2, 1]` — turn 1 fires two tool calls), exhaustively. Covers
    /// replaying a whole batch (guarding #103) and crashing *inside* it,
    /// where resume re-runs only the un-recorded call.
    #[tokio::test]
    async fn every_boundary_of_a_parallel_script_is_equivalent() {
        let calls = [1usize, 2, 1];
        let spans = span_is_llm(&calls).len();
        let reference = run_reference_shaped(4242, &calls).await;
        for boundary in 0..spans {
            let resumed = run_interrupted_shaped(4242, &calls, boundary).await;
            assert_equivalent(&reference, &resumed, &format!("boundary {boundary}"));
        }
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig {
            cases: 24, ..Default::default()
        })]

        /// Random scripts × random boundaries × random seeds: the
        /// interrupted-and-resumed run is observationally identical
        /// to the uninterrupted one.
        #[test]
        fn interrupted_runs_are_observationally_equivalent(
            seed: u64,
            turns in 1usize..=3,
            boundary in 0usize..=6,
        ) {
            proptest::prop_assume!(boundary <= 2 * turns);
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("sim runtime");
            runtime.block_on(async {
                let reference = run_reference(seed, turns).await;
                let resumed = run_interrupted(seed, turns, boundary).await;
                assert_equivalent(
                    &reference,
                    &resumed,
                    &format!("seed {seed}, turns {turns}, boundary {boundary}"),
                );
            });
        }

        /// Random shapes (turns fire 1..=3 tool calls, so some are
        /// parallel batches) × random crash boundaries × random seeds:
        /// the interrupted-and-resumed run is observationally identical
        /// to the uninterrupted one — including a crash *inside* a batch,
        /// which re-runs only the un-recorded calls.
        #[test]
        fn parallel_interrupted_runs_are_observationally_equivalent(
            seed: u64,
            calls in proptest::collection::vec(1usize..=3, 1..=3),
            boundary in 0usize..13,
        ) {
            // Boundaries index spans: one llm span per turn, `calls[i]`
            // tool spans, and a final end-turn llm span.
            proptest::prop_assume!(boundary < span_is_llm(&calls).len());
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("sim runtime");
            runtime.block_on(async {
                let reference = run_reference_shaped(seed, &calls).await;
                let resumed = run_interrupted_shaped(seed, &calls, boundary).await;
                assert_equivalent(
                    &reference,
                    &resumed,
                    &format!("seed {seed}, calls {calls:?}, boundary {boundary}"),
                );
            });
        }
    }
}

#[cfg(test)]
mod sampling_resume {
    //! #824: a crash after a server-initiated sampling call resumes like
    //! any other crash. Sampling runs *inside* a tool call, so its WAL
    //! row is not a reducer turn: resume must replay the agent turns and
    //! the tool results around it, keep its spend, and number Rounds
    //! exactly as the live run did.
    //!
    //! The script is two tool turns and an end turn; the first tool call
    //! samples once. Every top-level span's first publish is a crash
    //! point (the `resume_equivalence` geometry — the sampling triple is
    //! nested inside the first tool span, so the boundaries are read off
    //! the reference trace instead of computed). A crash after the
    //! sampling tool call finished must resume to exactly the
    //! uninterrupted run. A crash before it ran re-runs the tool on
    //! resume, where nothing can service sampling (ADR-0018 §5), so it
    //! must resume to exactly a run whose sampling went unserviced.
    //! Pricing is on, so "exactly" covers spend as well as Rounds.

    use std::collections::HashMap;

    use super::resume_equivalence::{RunResult, assert_equivalent, summary_of};
    use super::tests::{end_turn, sim_tool_call};
    use super::*;
    use crate::events::{CompletedPayload, LlmCallOrigin, StopReason, TokenUsage};
    use crate::llm::{ChatResponse, LlmError};
    use crate::pricing::ModelPricing;
    use crate::test_support::oracle::observational_trace;
    use crate::worker::ResumeError;

    const SEED: u64 = 824;

    /// One model call the script makes, in the order the fixture serves
    /// them — the sampling call is served between the agent turn that
    /// called the tool and the next agent turn.
    #[derive(Clone)]
    enum Call {
        Agent(ChatResponse),
        Sampling { fails: bool },
    }

    /// The script; `sampling` is the sampling call's fate, or `None` for
    /// a run in which nothing services it (no sampling call is made).
    fn script(sampling: Option<bool>) -> Vec<Call> {
        let mut calls = vec![Call::Agent(sim_tool_call("c0"))];
        if let Some(fails) = sampling {
            calls.push(Call::Sampling { fails });
        }
        calls.push(Call::Agent(sim_tool_call("c1")));
        calls.push(Call::Agent(end_turn("all-done")));
        calls
    }

    fn load(llm: &FixtureClient, calls: &[Call]) {
        for call in calls {
            match call {
                Call::Agent(response) => llm.push_response(response.clone()),
                Call::Sampling { fails: false } => llm.push_response(sampled_answer()),
                Call::Sampling { fails: true } => llm.push_error(LlmError::RequestFailed(
                    "sim: the sampling provider gave up".to_string(),
                )),
            }
        }
    }

    fn sampled_answer() -> ChatResponse {
        ChatResponse {
            parts: crate::events::assistant_parts(Some("sampled text".to_string()), vec![]),
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage {
                input_tokens: 40,
                output_tokens: 12,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                cache_write_5m_tokens: None,
                cache_write_1h_tokens: None,
                reasoning_tokens: None,
            },
            reported_cost_usd: None,
        }
    }

    fn rates() -> ModelPricing {
        ModelPricing {
            input_per_million: 10.0,
            output_per_million: 50.0,
            cache_read_per_million: None,
            cache_write_per_million: None,
            cache_write_1h_per_million: None,
        }
    }

    fn pricing() -> Arc<PricingTable> {
        let mut entries = HashMap::new();
        entries.insert("claude-sim".to_string(), rates());
        Arc::new(PricingTable::from_map(entries))
    }

    /// A priced world whose agent is granted sampling and whose first
    /// tool dispatch samples once.
    async fn world() -> SimWorld {
        let world = SimWorld::with_sampling(SEED, 5.0, pricing()).await;
        world.tool.sample_on(&[0]);
        world.tool.push_output(ToolResult::ok("out-0"));
        world.tool.push_output(ToolResult::ok("out-1"));
        world
    }

    fn result(world: &SimWorld, outcome: &InvocationOutcome) -> RunResult {
        RunResult {
            observed: observational_trace(&world.sink.events()),
            summary: summary_of(outcome),
            dispatches: world.tool.dispatches().lock().unwrap().clone(),
        }
    }

    /// The uninterrupted run whose first tool call samples, with the
    /// sampling call answered or failing — and its raw events, which the
    /// crash points are read from.
    async fn reference(fails: bool) -> (RunResult, Vec<Event>) {
        let world = world().await;
        let llm = FixtureClient::new();
        load(&llm, &script(Some(fails)));
        let outcome = world
            .run_with_sampling(&llm, world.tool.sampling_channel())
            .await
            .expect("reference run");
        let sampled = world.tool.sampled();
        assert_eq!(sampled.len(), 1, "one sampling request: {sampled:?}");
        assert_eq!(
            matches!(sampled[0], SampledOutcome::Declined(_)),
            fails,
            "a failed sampling call declines, an answered one does not: {sampled:?}"
        );
        (result(&world, &outcome), world.sink.events())
    }

    /// The uninterrupted run in which nothing services the tool's
    /// sampling request — what a run that executes the sampling tool
    /// after a resume sees.
    async fn reference_unserviced() -> RunResult {
        let world = world().await;
        let llm = FixtureClient::new();
        load(&llm, &script(None));
        let outcome = world.run(&llm).await.expect("unserviced reference run");
        assert_eq!(world.tool.sampled(), vec![SampledOutcome::Unserviced]);
        result(&world, &outcome)
    }

    /// Every top-level span's first publish: each agent turn's
    /// `llm.request` and each tool span's `tool.call`. The sampling
    /// call's own publishes are nested inside a tool span and covered by
    /// [`a_crash_inside_the_sampling_call_is_refused_as_ambiguous`].
    fn span_boundaries(events: &[Event]) -> Vec<usize> {
        events
            .iter()
            .enumerate()
            .filter_map(|(i, event)| match &event.payload {
                EventPayload::LlmRequest(p) if p.origin == LlmCallOrigin::AgentTurn => Some(i),
                EventPayload::ToolCall(_) => Some(i),
                _ => None,
            })
            .collect()
    }

    struct Resumed {
        world: SimWorld,
        sampled_before_crash: bool,
        outcome: Result<InvocationOutcome, ExecutorError>,
        resume_llm: FixtureClient,
        remaining: usize,
    }

    /// Crash at publish `fault`, then resume with the calls the crashed
    /// run had not made — less a sampling call that had not happened,
    /// because a resumed run cannot make one.
    async fn crash_and_resume(fails: bool, fault: usize) -> Resumed {
        let world = world().await;
        let calls = script(Some(fails));
        let llm = FixtureClient::new();
        load(&llm, &calls);
        world.sink.fail_publish_at(fault);
        let err = world
            .run_with_sampling(&llm, world.tool.sampling_channel())
            .await
            .expect_err("must crash at the fault");
        assert!(
            matches!(err, ExecutorError::Bus(_)),
            "expected the injected fault at publish {fault}, got {err:?}"
        );
        let sampled_before_crash = !world.tool.sampled().is_empty();

        let remaining: Vec<Call> = calls[llm.requests().len()..]
            .iter()
            .filter(|call| matches!(call, Call::Agent(_)))
            .cloned()
            .collect();
        let resume_llm = FixtureClient::new();
        load(&resume_llm, &remaining);
        let outcome = world.resume(&resume_llm).await;
        Resumed {
            world,
            sampled_before_crash,
            outcome,
            resume_llm,
            remaining: remaining.len(),
        }
    }

    async fn every_boundary_is_equivalent(fails: bool) {
        let (sampled, events) = reference(fails).await;
        let unserviced = reference_unserviced().await;
        let boundaries = span_boundaries(&events);
        assert_eq!(
            boundaries.len(),
            5,
            "three agent turns and two tool spans: {boundaries:?}"
        );
        let mut after_sampling = 0;
        for fault in boundaries {
            let run = crash_and_resume(fails, fault).await;
            let outcome = run
                .outcome
                .unwrap_or_else(|err| panic!("resume after a crash at publish {fault}: {err:?}"));
            assert_eq!(
                run.resume_llm.requests().len(),
                run.remaining,
                "the resumed run makes exactly the calls left (publish {fault})"
            );
            let resumed = result(&run.world, &outcome);
            if run.sampled_before_crash {
                after_sampling += 1;
                assert_equivalent(&sampled, &resumed, &format!("crash at publish {fault}"));
            } else {
                assert_eq!(
                    run.world.tool.sampled(),
                    vec![SampledOutcome::Unserviced],
                    "the tool ran on resume, where nothing services sampling (publish {fault})"
                );
                assert_equivalent(&unserviced, &resumed, &format!("crash at publish {fault}"));
            }
        }
        // The second agent turn, its tool span and the end turn all come
        // after the sampling tool call — the boundaries #824 broke.
        assert_eq!(after_sampling, 3, "boundaries after the sampling call");
    }

    /// A crash at every span boundary of a sampling script resumes to the
    /// reference: the sampled run when the sampling tool call finished
    /// before the crash, the unserviced run when it had not yet run.
    #[tokio::test]
    async fn every_boundary_of_a_sampling_script_is_equivalent() {
        every_boundary_is_equivalent(false).await;
    }

    /// The same sweep when the sampling model call fails. Live, a failed
    /// sampling call declines the server's request and the agent goes on
    /// (ADR-0018), so a resume after one must reach the same end instead
    /// of turning the errored row into the invocation's terminal failure.
    #[tokio::test]
    async fn every_boundary_after_a_failed_sampling_call_is_equivalent() {
        every_boundary_is_equivalent(true).await;
    }

    /// A crash inside the sampling call leaves its tool call dispatched
    /// and not completed — the tool's side effect is in flight — so
    /// resume refuses as ambiguous, whatever state the sampling row had
    /// reached, and does not re-run the tool.
    #[tokio::test]
    async fn a_crash_inside_the_sampling_call_is_refused_as_ambiguous() {
        let (_, events) = reference(false).await;
        let sampling_call = events
            .iter()
            .find_map(|event| match &event.payload {
                EventPayload::LlmRequest(p) if p.origin != LlmCallOrigin::AgentTurn => {
                    Some(p.call_id)
                }
                _ => None,
            })
            .expect("the sampling call's llm.request");
        let nested: Vec<usize> = events
            .iter()
            .enumerate()
            .filter(|(_, event)| {
                let call_id = match &event.payload {
                    EventPayload::LlmRequest(p) => p.call_id,
                    EventPayload::LlmDispatched(p) => p.call_id,
                    EventPayload::LlmResponse(p) => p.call_id,
                    _ => return false,
                };
                call_id == sampling_call
            })
            .map(|(i, _)| i)
            .collect();
        assert_eq!(nested.len(), 3, "request, dispatched, response: {nested:?}");
        for fault in nested {
            let run = crash_and_resume(false, fault).await;
            assert!(
                matches!(
                    run.outcome,
                    Err(ExecutorError::Resume(ResumeError::AmbiguousWal { .. }))
                ),
                "crash at publish {fault}: {:?}",
                run.outcome
            );
            assert_eq!(
                run.world.tool.dispatches().lock().unwrap().len(),
                1,
                "a refused resume must not re-run the tool (publish {fault})"
            );
        }
    }

    /// A crash at the sampling call's `llm.response` leaves its tool call
    /// ambiguous, and the run waits for an operator. Once the operator has
    /// the tool's interrupted result recorded (`fq invocation resume`), the
    /// resume publishes the lost `llm.response` first, itself, so the
    /// sampling call's cost is on the stream once (issue 1168).
    #[tokio::test]
    async fn an_operators_resume_publishes_a_lost_sampling_response() {
        let (_, events) = reference(false).await;
        let fault = events
            .iter()
            .position(|event| {
                matches!(&event.payload, EventPayload::LlmResponse(p)
                    if p.origin != LlmCallOrigin::AgentTurn)
            })
            .expect("the sampling call's llm.response");
        let run = crash_and_resume(false, fault).await;
        assert!(
            matches!(
                run.outcome,
                Err(ExecutorError::Resume(ResumeError::AmbiguousWal { .. }))
            ),
            "{:?}",
            run.outcome
        );
        let lost = run.world.sink.refused();
        let [lost] = &lost[..] else {
            panic!("one lost publish: {lost:?}");
        };
        assert!(lost.envelope.cost.is_some(), "the sampling call is billed");
        let inv = run.world.invocation_id();
        run.world
            .store
            .inject_interrupted_results(&inv.to_string())
            .await
            .unwrap();
        let from = run.world.sink.events().len();
        let outcome = run.world.resume(&run.resume_llm).await;
        assert!(
            matches!(outcome, Ok(InvocationOutcome::Completed { .. })),
            "{outcome:?}"
        );
        let events = run.world.sink.events();
        assert_eq!(
            serde_json::to_value(&events[from]).unwrap(),
            serde_json::to_value(lost).unwrap(),
            "the resume publishes the lost sampling llm.response, itself, first"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event.envelope.event_id == lost.envelope.event_id)
                .count(),
            1,
            "once"
        );
    }

    /// Rounds number agent turns: the sampling call and the result of the
    /// tool call it ran inside both belong to the turn that called the
    /// tool, so the next agent turn is Round 2, not 3.
    #[tokio::test]
    async fn a_sampling_call_belongs_to_the_round_of_its_tool_call() {
        let (_, events) = reference(false).await;
        let rounds: Vec<(&str, u64)> = events
            .iter()
            .filter_map(|event| match &event.payload {
                EventPayload::LlmResponse(p) if p.origin == LlmCallOrigin::AgentTurn => {
                    Some(("agent", p.round))
                }
                EventPayload::LlmResponse(p) => Some(("sampling", p.round)),
                EventPayload::ToolResult(p) => Some(("tool", p.round)),
                _ => None,
            })
            .collect();
        assert_eq!(
            rounds,
            vec![
                ("agent", 1),
                ("sampling", 1),
                ("tool", 1),
                ("agent", 2),
                ("tool", 2),
                ("agent", 3),
            ]
        );
    }

    /// The figures a resumed run must reproduce: three agent turns are
    /// three LLM calls, and the sampling call's spend is in the total.
    #[tokio::test]
    async fn sampling_spend_is_in_the_total_but_not_in_the_call_count() {
        let (_, events) = reference(false).await;
        let completed: CompletedPayload = events
            .iter()
            .find_map(|event| match &event.payload {
                EventPayload::Completed(p) => Some(p.clone()),
                _ => None,
            })
            .expect("invocation.completed");
        assert_eq!(completed.total_llm_calls, 3, "agent turns only");
        let sampling_cost = rates().calculate(&sampled_answer().usage).2;
        let expected = [
            sim_tool_call("c0").usage,
            sim_tool_call("c1").usage,
            end_turn("all-done").usage,
        ]
        .iter()
        .map(|usage| rates().calculate(usage).2)
        .sum::<f64>()
            + sampling_cost;
        assert!(sampling_cost > 0.0);
        assert!(
            (completed.total_cost - expected).abs() < 1e-12,
            "total {} != {expected}",
            completed.total_cost
        );
    }
}

#[cfg(test)]
mod server_request_caps {
    //! #831: how many requests a server may send back to the host, driven
    //! through the select loop a live run services them in. Each scripted
    //! tool call samples back to back, waiting for every reply, the way a
    //! server holding one `tools/call` open does — so the per-tool-call
    //! count, the per-invocation count, and the point where one starts
    //! again are the runner's real ones, not a test's imitation of them.
    //!
    //! The caps are at their defaults, 8 per tool call and 100 per
    //! invocation. A declined request must never reach a model, so each
    //! script carries exactly the answers the admitted requests consume:
    //! a request served past a cap would eat the next agent turn's
    //! response and derail the run.

    use std::time::Duration;

    use super::tests::{end_turn, sim_tool_call};
    use super::*;
    use crate::events::{LlmCallOrigin, StopReason, TokenUsage};
    use crate::llm::ChatResponse;

    const SEED: u64 = 831;

    /// A hermetic run of a hundred-odd scripted calls finishes in well
    /// under a second; the deadline is there so a regression that loops
    /// fails instead of hanging the suite.
    const RUN_DEADLINE: Duration = Duration::from_secs(60);

    fn sampled_answer() -> ChatResponse {
        ChatResponse {
            parts: crate::events::assistant_parts(Some("sampled text".to_string()), vec![]),
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage {
                input_tokens: 40,
                output_tokens: 12,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                cache_write_5m_tokens: None,
                cache_write_1h_tokens: None,
                reasoning_tokens: None,
            },
            reported_cost_usd: None,
        }
    }

    async fn world() -> SimWorld {
        SimWorld::with_sampling(SEED, 5.0, Arc::new(PricingTable::empty())).await
    }

    /// The run's result, left for the caller to judge after the requests:
    /// a request served past a cap eats a scripted answer, and the run
    /// that then runs out of script is the symptom, not the finding.
    async fn run(
        world: &SimWorld,
        llm: &FixtureClient,
    ) -> Result<InvocationOutcome, ExecutorError> {
        tokio::time::timeout(
            RUN_DEADLINE,
            world.run_with_sampling(llm, world.tool.sampling_channel()),
        )
        .await
        .expect("the run finishes inside its deadline")
    }

    /// The `llm.request` events published for server-initiated calls.
    fn server_llm_requests(world: &SimWorld) -> usize {
        world
            .sink
            .events()
            .iter()
            .filter(|event| {
                matches!(&event.payload, EventPayload::LlmRequest(p)
                    if p.origin != LlmCallOrigin::AgentTurn)
            })
            .count()
    }

    fn declined_by(outcome: &SampledOutcome, cap: &str, key: &str) -> bool {
        matches!(outcome, SampledOutcome::Declined(message)
            if message.contains(cap) && message.contains(key))
    }

    /// The ninth request inside one tool call is declined, naming the cap,
    /// before it reaches a model: eight `llm.request`s, not nine. The run
    /// carries on and completes — a cap is a decline, not a failure.
    #[tokio::test]
    async fn the_ninth_request_in_one_tool_call_is_declined_before_any_model_call() {
        let world = world().await;
        world.tool.sample_times_on(&[0], 9);
        let llm = FixtureClient::new();
        llm.push_response(sim_tool_call("c0"));
        for _ in 0..8 {
            llm.push_response(sampled_answer());
        }
        llm.push_response(end_turn("done"));

        let outcome = run(&world, &llm).await;

        let sampled = world.tool.sampled();
        assert_eq!(sampled.len(), 9, "the tool sent nine requests: {sampled:?}");
        assert!(
            sampled[..8].iter().all(|o| *o == SampledOutcome::Answered),
            "the first eight are answered: {sampled:?}"
        );
        assert!(
            declined_by(&sampled[8], "cap of 8", "max_server_requests_per_tool_call"),
            "the ninth is declined, naming the cap: {:?}",
            sampled[8]
        );
        assert_eq!(
            server_llm_requests(&world),
            8,
            "the declined request publishes no llm.request"
        );
        assert!(
            matches!(outcome, Ok(InvocationOutcome::Completed { .. })),
            "the invocation carries on: {outcome:?}"
        );
    }

    /// The per-tool-call count starts again with each tool call; the
    /// invocation's does not. Thirteen tool calls of eight requests each
    /// stay inside the per-call cap every time, and come to 104: the
    /// invocation cap admits the first 100 and declines the last four.
    #[tokio::test]
    async fn the_invocation_cap_trips_across_tool_calls() {
        const CALLS: usize = 13;
        const PER_CALL: usize = 8;
        const ADMITTED: usize = 100;
        let world = world().await;
        world
            .tool
            .sample_times_on(&(0..CALLS).collect::<Vec<_>>(), PER_CALL);
        let llm = FixtureClient::new();
        let mut answers = 0;
        for call in 0..CALLS {
            llm.push_response(sim_tool_call(&format!("c{call}")));
            for _ in 0..PER_CALL {
                if answers < ADMITTED {
                    llm.push_response(sampled_answer());
                    answers += 1;
                }
            }
        }
        llm.push_response(end_turn("done"));

        let outcome = run(&world, &llm).await;

        let sampled = world.tool.sampled();
        assert_eq!(sampled.len(), CALLS * PER_CALL, "{sampled:?}");
        assert!(
            sampled[..ADMITTED]
                .iter()
                .all(|o| *o == SampledOutcome::Answered),
            "no tool call reached the per-call cap: {sampled:?}"
        );
        for refused in &sampled[ADMITTED..] {
            assert!(
                declined_by(refused, "cap of 100", "max_server_requests_per_invocation"),
                "past the hundredth, every request is declined naming the invocation cap: \
                 {refused:?}"
            );
        }
        assert_eq!(server_llm_requests(&world), ADMITTED);
        assert!(
            matches!(outcome, Ok(InvocationOutcome::Completed { .. })),
            "{outcome:?}"
        );
    }
}

#[cfg(test)]
mod crash_dst {
    //! Slice 5 (claims R2, R3, R1-under-faults): the crash DST.
    //!
    //! Every publish index of a scripted run is a fault point. The
    //! WAL writes and publishes interleave strictly, so the fault
    //! index determines the WAL state the crash leaves behind:
    //! span-first publish → intent-only (SafeResume), span-middle →
    //! dispatched-without-completed (Ambiguous — on the tool path
    //! the side effect has already run), span-last →
    //! completed-with-events-lost (SafeReplay), terminal publishes →
    //! terminal row with the archive hand-off incomplete (healed by
    //! the sweeper). Each point is checked for: crash trace is a
    //! canonical prefix (R1-under-faults), `categorise` predicts
    //! resume's behaviour (R2), and tools execute at most once per
    //! logical call — exactly once wherever auto-recovery proceeds,
    //! never re-executed where it refuses (R3).

    use std::collections::HashSet;

    use super::resume_equivalence::{RunResult, load_fixture, run_reference, script, summary_of};
    use super::*;
    use crate::llm::{ChatResponse, LlmError};
    use crate::test_support::events::event_kind_of;
    use crate::test_support::oracle::{
        check_invocation_trace, check_invocation_trace_prefix, check_resume_trace,
        observational_trace,
    };
    use crate::worker::recovery::{RecoveryCategory, categorise};
    use crate::worker::store::DispatchStatus;
    use crate::worker::{ArchiveRetrySweeper, KeptEvents};

    /// What the fault-index geometry says the crash must leave.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    enum Expect {
        /// Fault at the `triggered` publish: nothing persisted.
        NothingPersisted,
        SafeResume,
        Ambiguous,
        SafeReplay,
        /// Fault at a terminal publish: the row is already terminal;
        /// resume refuses and the archive sweeper heals.
        AlreadyTerminal,
    }

    fn total_publishes(turns: usize) -> usize {
        6 * turns + 6
    }

    /// The publish index of `completed`; `invocation.archived` follows it.
    fn completed_idx(turns: usize) -> usize {
        6 * turns + 4
    }

    fn expect_for(fault: usize, turns: usize) -> Expect {
        let completed_idx = completed_idx(turns);
        if fault == 0 {
            Expect::NothingPersisted
        } else if fault >= completed_idx {
            Expect::AlreadyTerminal
        } else {
            match (fault - 1) % 3 {
                0 => Expect::SafeResume,
                1 => Expect::Ambiguous,
                _ => Expect::SafeReplay,
            }
        }
    }

    fn queue_outputs(world: &SimWorld, turns: usize) {
        for k in 0..turns {
            world.tool.push_output(ToolResult::ok(format!("out-{k}")));
        }
    }

    /// Run to the injected crash; assert it surfaced as the fault.
    async fn crash_at(seed: u64, turns: usize, fault: usize) -> (SimWorld, Vec<ChatResponse>) {
        let world = SimWorld::new(seed, 5.0).await;
        queue_outputs(&world, turns);
        let responses = script(turns);
        world.sink.fail_publish_at(fault);
        let llm = FixtureClient::new();
        load_fixture(&llm, &responses);
        let err = world.run(&llm).await.expect_err("must crash at the fault");
        assert!(
            matches!(err, ExecutorError::Bus(_)),
            "expected the injected fault, got {err:?}"
        );
        (world, responses)
    }

    /// Categorise the (single) in-flight invocation's WAL directly.
    pub(super) async fn wal_category(world: &SimWorld, inv: &str) -> RecoveryCategory {
        let state = world
            .store
            .get_invocation_state(inv)
            .await
            .unwrap()
            .expect("state row");
        let tools = world
            .store
            .list_tool_dispatches_for_invocation(inv)
            .await
            .unwrap();
        let llms = world
            .store
            .list_llm_dispatches_for_invocation(inv)
            .await
            .unwrap();
        categorise(&state, &tools, &llms)
    }

    pub(super) async fn completed_llm_turns(world: &SimWorld, inv: &str) -> usize {
        world
            .store
            .list_llm_dispatches_for_invocation(inv)
            .await
            .unwrap()
            .iter()
            .filter(|r| r.status == DispatchStatus::Completed)
            .count()
    }

    fn assert_prefix_canonical(events: &[Event], label: &str) {
        if let Err(violations) = check_invocation_trace_prefix(events) {
            let lines: Vec<String> = violations.iter().map(|v| format!("  - {v}")).collect();
            panic!(
                "crash trace not a canonical prefix ({label}):\n{}",
                lines.join("\n")
            );
        }
    }

    /// Phase 2 exit criterion, **lost `completed` publish** (#823), and
    /// its twin for a `failed` the reducer decides (#946): the fault left
    /// a terminal row whose terminal event (or `invocation.archived`)
    /// never reached the bus. One sweep must re-emit exactly what was
    /// lost, after which the trace is the uninterrupted run's — the
    /// outcome (task status, summary, totals; or the failure's kind,
    /// message and partial totals) survives the crash instead of being
    /// archived without it.
    ///
    /// `lost_terminal` is the terminal event the fault index says was
    /// refused (`"completed"` or `"failed"`), or `None` when the fault
    /// fell on `invocation.archived` after it. A lost terminal event comes
    /// back as *the same event* the fault refused, envelope and
    /// `event_id` included. Delivery is at-least-once: had the original
    /// landed, JetStream's `Nats-Msg-Id` dedup would drop the copy inside
    /// the stream's 120 s `duplicate_window`, and past it a consumer
    /// idempotent on `event_id` (the projection's upsert) would still see
    /// one event. Once it is out, a further sweep (the ack still pending)
    /// republishes `invocation.archived` alone.
    async fn assert_lost_terminal_publish_heals(
        world: &SimWorld,
        fault: usize,
        lost_terminal: Option<&'static str>,
        reference: &RunResult,
        label: &str,
    ) {
        let lost = world.sink.refused();
        world.sink.clear_fault();
        let sweeper = ArchiveRetrySweeper::new_with_sink(
            Arc::clone(&world.sink) as Arc<dyn EventSink>,
            WorkerId::new("sim-worker").unwrap(),
            Arc::clone(&world.store),
            Arc::clone(&world.runner) as Arc<dyn KeptEvents>,
        );
        let mut warned = HashSet::new();
        let kinds = |events: &[Event]| -> Vec<&'static str> {
            events.iter().map(|e| event_kind_of(&e.payload)).collect()
        };

        sweeper.sweep_once(&mut warned).await.unwrap();
        let events = world.sink.events();
        let want: Vec<&str> = lost_terminal
            .into_iter()
            .chain(["invocation_archived"])
            .collect();
        assert_eq!(
            kinds(&events[fault..]),
            want,
            "one sweep re-emits what the crash lost ({label})"
        );
        if let Some(terminal) = lost_terminal {
            assert_eq!(kinds(&lost), [terminal], "({label})");
            assert_eq!(
                serde_json::to_value(&events[fault]).unwrap(),
                serde_json::to_value(&lost[0]).unwrap(),
                "the republished `{terminal}` is the lost event itself, event_id included ({label})"
            );
        }
        if let Err(violations) = check_invocation_trace(&events) {
            let lines: Vec<String> = violations.iter().map(|v| format!("  - {v}")).collect();
            panic!(
                "healed trace not canonical ({label}):\n{}",
                lines.join("\n")
            );
        }
        let healed = observational_trace(&events);
        for (i, (got, want)) in healed.iter().zip(&reference.observed).enumerate() {
            assert_eq!(got, want, "healed trace diverges at event {i} ({label})");
        }
        assert_eq!(healed.len(), reference.observed.len(), "({label})");

        sweeper.sweep_once(&mut warned).await.unwrap();
        assert_eq!(
            kinds(&world.sink.events()[events.len()..]),
            ["invocation_archived"],
            "a published outcome is never re-emitted ({label})"
        );
    }

    /// A fault on a terminal publish: the row is already terminal, so
    /// resume refuses it. The archive hand-off is incomplete but
    /// healable — the row is terminal and un-acked, so the sweeper must
    /// pick it up, and must restore what was lost.
    async fn assert_left_to_the_sweeper(world: &SimWorld, label: &str) {
        let inv = world.invocation_id().to_string();
        let err = world
            .runner
            .resume(&world.agent, &FixtureClient::new(), world.invocation_id())
            .await
            .expect_err("terminal rows must refuse resume");
        assert!(
            err.to_string().contains("already terminal"),
            "({label}) got: {err}"
        );
        let pending = world.store.list_archive_pending().await.unwrap();
        assert_eq!(pending.len(), 1, "sweeper must see the row ({label})");
        assert_eq!(pending[0].invocation_id, inv);
    }

    /// The full matrix at one fault point. Returns a short label of
    /// the branch taken, for the sweep's coverage sanity check.
    async fn check_fault_point(
        seed: u64,
        turns: usize,
        fault: usize,
        reference: &RunResult,
    ) -> Expect {
        let label = format!("seed {seed}, turns {turns}, fault {fault}");
        let (world, responses) = crash_at(seed, turns, fault).await;
        let crash_events = world.sink.events();
        assert_eq!(
            crash_events.len(),
            fault,
            "sink must hold exactly the pre-fault publishes ({label})"
        );
        assert_prefix_canonical(&crash_events, &label);

        let expected = expect_for(fault, turns);
        match expected {
            Expect::NothingPersisted => {
                let in_flight = world.store.find_in_flight_invocations().await.unwrap();
                assert!(in_flight.is_empty(), "no residue expected ({label})");
            }
            Expect::AlreadyTerminal => {
                assert_left_to_the_sweeper(&world, &label).await;
                let lost = (fault == completed_idx(turns)).then_some("completed");
                assert_lost_terminal_publish_heals(&world, fault, lost, reference, &label).await;
            }
            Expect::Ambiguous => {
                let inv = world.invocation_id().to_string();
                assert_eq!(
                    wal_category(&world, &inv).await,
                    RecoveryCategory::Ambiguous,
                    "({label})"
                );
                let before = world.tool.dispatches().lock().unwrap().len();
                let err = world
                    .runner
                    .resume(&world.agent, &FixtureClient::new(), world.invocation_id())
                    .await
                    .expect_err("ambiguous WAL must refuse auto-resume");
                assert!(
                    err.to_string().contains("ambiguous"),
                    "({label}) got: {err}"
                );
                assert_eq!(
                    world.tool.dispatches().lock().unwrap().len(),
                    before,
                    "refusal must not re-dispatch tools ({label})"
                );
            }
            Expect::SafeResume | Expect::SafeReplay => {
                let inv = world.invocation_id().to_string();
                let category = wal_category(&world, &inv).await;
                let want = if expected == Expect::SafeResume {
                    RecoveryCategory::SafeResume
                } else {
                    RecoveryCategory::SafeReplay
                };
                assert_eq!(category, want, "({label})");

                let consumed = completed_llm_turns(&world, &inv).await;
                let resume_llm = FixtureClient::new();
                load_fixture(&resume_llm, &responses[consumed..]);
                let outcome = world.resume(&resume_llm).await.expect("auto-resume");
                assert_eq!(
                    summary_of(&outcome),
                    reference.summary,
                    "outcome must match the uninterrupted run ({label})"
                );
                assert_eq!(
                    world.tool.dispatches().lock().unwrap().len(),
                    turns,
                    "each logical tool call exactly once across crash+resume ({label})"
                );
                let resume_events = &world.sink.events()[fault..];
                if let Err(violations) = check_resume_trace(resume_events) {
                    let lines: Vec<String> =
                        violations.iter().map(|v| format!("  - {v}")).collect();
                    panic!(
                        "resume trace not canonical ({label}):\n{}",
                        lines.join("\n")
                    );
                }
                // A crash at an `llm.response` lost it. The resume publishes
                // that very event first, and the run reads as the
                // uninterrupted one (issue 1168).
                let lost = world.sink.refused();
                if let [lost] = &lost[..]
                    && matches!(lost.payload, EventPayload::LlmResponse(_))
                {
                    assert_eq!(
                        serde_json::to_value(&resume_events[0]).unwrap(),
                        serde_json::to_value(lost).unwrap(),
                        "the resume publishes the lost llm.response, itself, first ({label})"
                    );
                    assert_eq!(
                        observational_trace(&world.sink.events()),
                        reference.observed,
                        "the resumed run reads as the uninterrupted one ({label})"
                    );
                }
            }
        }
        expected
    }

    /// Every publish index of a fixed two-turn script.
    #[tokio::test]
    async fn exhaustive_fault_sweep_covers_the_wal_lattice() {
        let turns = 2;
        let reference = run_reference(77, turns).await;
        let mut seen = HashSet::new();
        for fault in 0..total_publishes(turns) {
            seen.insert(check_fault_point(77, turns, fault, &reference).await);
        }
        // The sweep must have exercised every lattice class.
        assert_eq!(seen.len(), 5, "all five WAL classes covered: {seen:?}");
    }

    /// Phase 2 exit criterion, **lost `completed` publish** (#823): see
    /// [`assert_lost_terminal_publish_heals`]. The exhaustive sweep above
    /// reaches this fault point too; it is named here so the criterion
    /// can be found, and run, on its own.
    #[tokio::test]
    async fn lost_completed_publish_is_healed_with_its_outcome() {
        let turns = 2;
        let reference = run_reference(77, turns).await;
        assert_eq!(
            check_fault_point(77, turns, completed_idx(turns), &reference).await,
            Expect::AlreadyTerminal
        );
    }

    /// `turns` scripted tool turns against an agent capped at `turns`
    /// model turns: the harness ends the run itself on the last one
    /// (`NextAction::Failed`, `MaxIterations`), before that turn's tool
    /// runs, and the trace ends `failed` → `invocation.archived`.
    async fn capped_world(seed: u64, turns: usize) -> (SimWorld, FixtureClient) {
        let world = SimWorld::with_max_iterations(seed, 5.0, turns as u32).await;
        queue_outputs(&world, turns);
        let llm = FixtureClient::new();
        load_fixture(&llm, &script(turns));
        (world, llm)
    }

    /// The uninterrupted capped run, and the publish index of its `failed`.
    async fn capped_reference(seed: u64, turns: usize) -> (RunResult, usize) {
        let (world, llm) = capped_world(seed, turns).await;
        let err = world.run(&llm).await.expect_err("the cap ends the run");
        assert!(
            matches!(
                err,
                ExecutorError::InvocationFailed {
                    kind: crate::events::FailureKind::MaxIterations,
                    ..
                }
            ),
            "the reducer decides the failure, got {err:?}"
        );
        let events = world.sink.events();
        let kinds: Vec<_> = events.iter().map(|e| event_kind_of(&e.payload)).collect();
        let failed_idx = kinds
            .iter()
            .position(|kind| *kind == "failed")
            .expect("the capped run publishes failed");
        assert_eq!(kinds[failed_idx..], ["failed", "invocation_archived"]);
        let reference = RunResult {
            observed: observational_trace(&events),
            summary: None,
            dispatches: world.tool.dispatches().lock().unwrap().clone(),
        };
        (reference, failed_idx)
    }

    /// The reducer-decided twin of the criterion above (#946). A `failed`
    /// the harness decides — here the iteration ceiling — reaches the
    /// loop's terminal upsert like `completed` does, so a crash at its
    /// publish leaves a terminal row and nothing else that knows the
    /// failure's kind, message, phase or partial totals. One sweep must
    /// re-emit that `failed`, the lost event itself, then
    /// `invocation.archived`. The fault on the `invocation.archived` after
    /// it checks the other half: a `failed` that did go out is stamped,
    /// and never re-emitted.
    #[tokio::test]
    async fn lost_failed_publish_is_healed_with_its_outcome() {
        let (seed, turns) = (77, 2);
        let (reference, failed_idx) = capped_reference(seed, turns).await;
        for (fault, lost) in [(failed_idx, Some("failed")), (failed_idx + 1, None)] {
            let label = format!("seed {seed}, turns {turns} capped, fault {fault}");
            let (world, llm) = capped_world(seed, turns).await;
            world.sink.fail_publish_at(fault);
            let err = world.run(&llm).await.expect_err("must crash at the fault");
            assert!(
                matches!(err, ExecutorError::Bus(_)),
                "expected the injected fault, got {err:?} ({label})"
            );
            let crash_events = world.sink.events();
            assert_eq!(crash_events.len(), fault, "({label})");
            assert_prefix_canonical(&crash_events, &label);
            assert_left_to_the_sweeper(&world, &label).await;
            assert_lost_terminal_publish_heals(&world, fault, lost, &reference, &label).await;
        }
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig {
            cases: 24, ..Default::default()
        })]

        /// Random scripts × random fault points × random seeds.
        #[test]
        fn random_faults_recover_or_refuse(
            seed: u64,
            turns in 1usize..=3,
            fault in 0usize..24,
        ) {
            proptest::prop_assume!(fault < total_publishes(turns));
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("sim runtime");
            runtime.block_on(async {
                let reference = run_reference(seed, turns).await;
                check_fault_point(seed, turns, fault, &reference).await;
            });
        }
    }

    /// Crash during recovery itself: a second fault lands mid-resume,
    /// and a second resume still completes with tools exactly-once.
    #[tokio::test]
    async fn crash_while_resuming_then_second_resume_completes() {
        let turns = 2;
        let reference = run_reference(11, turns).await;
        // First crash: llm turn 1's response publish is lost, but its
        // WAL row completed → SafeReplay.
        let (world, responses) = crash_at(11, turns, 3).await;
        let inv = world.invocation_id();
        assert_eq!(
            wal_category(&world, &inv.to_string()).await,
            RecoveryCategory::SafeReplay
        );

        // Second fault: the resume publishes the lost response again
        // first (issue 1168), and its next publish, the tool span
        // opening, fails. Call the runner directly — SimWorld::resume
        // would clear the injected fault.
        world.sink.fail_publish_at(world.sink.events().len() + 1);
        let resume_llm = FixtureClient::new();
        load_fixture(&resume_llm, &responses[1..]);
        let err = world
            .runner
            .resume(&world.agent, &resume_llm, inv)
            .await
            .expect_err("second crash mid-resume");
        assert!(matches!(err, ExecutorError::Bus(_)));
        assert_eq!(
            wal_category(&world, &inv.to_string()).await,
            RecoveryCategory::SafeResume,
            "second crash left an intent-only tool row"
        );

        // Second resume completes; the tool still ran exactly once
        // per logical call across all three attempts.
        let resume_llm2 = FixtureClient::new();
        load_fixture(&resume_llm2, &responses[1..]);
        let outcome = world.resume(&resume_llm2).await.expect("second resume");
        assert_eq!(summary_of(&outcome), reference.summary);
        assert_eq!(world.tool.dispatches().lock().unwrap().len(), turns);
    }

    /// Terminal publishes lost → the sweeper republishes
    /// `invocation.archived` until acked; an ack (simulated as the
    /// row deletion it causes) stops the republishing.
    #[tokio::test]
    async fn lost_terminal_publishes_heal_via_the_sweeper() {
        let turns = 1;
        for fault_offset in [0usize, 1] {
            let fault = completed_idx(turns) + fault_offset; // completed / archived publish
            let (world, _) = crash_at(21, turns, fault).await;
            let inv = world.invocation_id().to_string();
            world.sink.clear_fault();

            let sweeper = ArchiveRetrySweeper::new_with_sink(
                Arc::clone(&world.sink) as Arc<dyn EventSink>,
                WorkerId::new("sim-worker").unwrap(),
                Arc::clone(&world.store),
                Arc::clone(&world.runner) as Arc<dyn KeptEvents>,
            );
            let mut warned = HashSet::new();

            let archived_count = |events: &[Event]| {
                events
                    .iter()
                    .filter(|e| {
                        matches!(e.payload, EventPayload::InvocationArchived(_))
                            && e.envelope.invocation_id.to_string() == inv
                    })
                    .count()
            };

            // Ack never arrives: every sweep republishes.
            sweeper.sweep_once(&mut warned).await.unwrap();
            assert_eq!(archived_count(&world.sink.events()), 1, "fault {fault}");
            sweeper.sweep_once(&mut warned).await.unwrap();
            assert_eq!(archived_count(&world.sink.events()), 2, "fault {fault}");

            // The republished payload carries the row's truth.
            let row = world
                .store
                .get_invocation_state(&inv)
                .await
                .unwrap()
                .expect("terminal row survives until acked");
            let last = world.sink.events().into_iter().last().unwrap();
            match last.payload {
                EventPayload::InvocationArchived(p) => {
                    assert_eq!(p.final_phase, row.phase);
                    assert_eq!(p.final_state_blob, row.state_blob);
                }
                other => panic!("expected archived republish, got {other:?}"),
            }

            // Ack: the consumer deletes the row; the sweep goes quiet.
            world.store.delete_invocation_state(&inv).await.unwrap();
            sweeper.sweep_once(&mut warned).await.unwrap();
            assert_eq!(archived_count(&world.sink.events()), 2, "fault {fault}");
        }
    }

    /// LLM provider error: the invocation fails canonically — the
    /// trace ends in a `failed` terminal + archived (full-oracle
    /// valid), the WAL row completes with `is_error`, and nothing is
    /// left in flight. A transport failure, not a rate limit: since
    /// #278 a `RateLimited` that reaches the runner is a deferral, which
    /// `resume_equivalence` covers.
    #[tokio::test]
    async fn llm_provider_error_fails_canonically() {
        let world = SimWorld::new(31, 5.0).await;
        let llm = FixtureClient::new();
        llm.push_error(LlmError::RequestFailed("sim: provider gave up".to_string()));

        let err = world.run(&llm).await.expect_err("provider error");
        assert!(matches!(err, ExecutorError::Llm(_)), "got {err:?}");

        let events = world.sink.events();
        if let Err(violations) = check_invocation_trace(&events) {
            let lines: Vec<String> = violations.iter().map(|v| format!("  - {v}")).collect();
            panic!("failed run's trace not canonical:\n{}", lines.join("\n"));
        }
        assert!(
            events
                .iter()
                .any(|e| matches!(e.payload, EventPayload::Failed(_)))
        );
        // #447: the failed *call* is its own atom, distinct from the
        // failed invocation. Without it the trail holds an
        // `llm.request` that simply trails off, and a consumer cannot
        // tell the call failing from the event being lost.
        assert!(
            events
                .iter()
                .any(|e| matches!(e.payload, EventPayload::LlmFailure(_))),
            "a provider error must publish llm.failure"
        );
        assert!(
            world
                .store
                .find_in_flight_invocations()
                .await
                .unwrap()
                .is_empty(),
            "a failed invocation must not linger in flight"
        );
    }
}

#[cfg(test)]
mod budget_properties {
    //! Slice 6 (claim R5): the budget ceiling, as properties.
    //!
    //! Enforcement semantics under test (from `run_model_with_llm`):
    //! the check is **post-call** — a call completes, its cost joins
    //! the totals, and only then is `total > budget` evaluated. So a
    //! `Completed` run's final cost is ≤ budget, a `BudgetExceeded`
    //! run's cost exceeds it by at most the crossing call, and no
    //! `llm.request` follows the trip. Crash/resume accumulation
    //! (pre-registered finding 1, fixed before the net existed) is
    //! closed here as a property: for any recoverable crash point,
    //! the resumed run trips at exactly the same total as the
    //! uninterrupted reference.

    use std::collections::HashMap;

    use super::resume_equivalence::load_fixture;
    use super::tests::{end_turn, sim_tool_call};
    use super::*;
    use crate::events::TokenUsage;
    use crate::llm::ChatResponse;
    use crate::pricing::ModelPricing;
    use crate::test_support::events::event_kind;
    use crate::test_support::oracle::check_invocation_trace;

    fn sim_rates() -> ModelPricing {
        ModelPricing {
            input_per_million: 10.0,
            output_per_million: 50.0,
            cache_read_per_million: Some(1.0),
            cache_write_per_million: Some(12.5),
            cache_write_1h_per_million: None,
        }
    }

    fn sim_pricing() -> Arc<PricingTable> {
        let mut entries = HashMap::new();
        entries.insert("claude-sim".to_string(), sim_rates());
        Arc::new(PricingTable::from_map(entries))
    }

    fn with_usage(mut response: ChatResponse, usage: TokenUsage) -> ChatResponse {
        response.usage = usage;
        response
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

    fn cost_of(u: &TokenUsage) -> f64 {
        sim_rates().calculate(u).2
    }

    /// A `turns`-tool-call script where every call carries `usages[k]`.
    fn priced_script(turns: usize, usages: &[TokenUsage]) -> Vec<ChatResponse> {
        assert_eq!(usages.len(), turns + 1);
        let mut responses: Vec<ChatResponse> = (0..turns)
            .map(|k| with_usage(sim_tool_call(&format!("c{k}")), usages[k]))
            .collect();
        responses.push(with_usage(end_turn("all-done"), usages[turns]));
        responses
    }

    fn llm_request_count(events: &[Event]) -> usize {
        events
            .iter()
            .filter(|e| event_kind(e) == "llm_request")
            .count()
    }

    fn failed_kind(events: &[Event]) -> Option<crate::events::FailureKind> {
        events.iter().find_map(|e| match &e.payload {
            EventPayload::Failed(p) => Some(p.error_kind),
            _ => None,
        })
    }

    /// Deterministic anchor: three calls at $1.50 each against a
    /// $2.00 budget must trip after the second call, with the
    /// crossing call's cost included and the trace canonical.
    #[tokio::test]
    async fn budget_trips_after_the_crossing_call() {
        let world = SimWorld::with_pricing(51, 2.0, sim_pricing()).await;
        world.tool.push_output(ToolResult::ok("out-0"));
        let usages = vec![usage(100_000, 10_000); 3]; // $1.50 each
        let llm = FixtureClient::new();
        load_fixture(&llm, &priced_script(2, &usages));

        let outcome = world.run(&llm).await.expect("run");
        let InvocationOutcome::BudgetExceeded { cost, .. } = outcome else {
            panic!("expected BudgetExceeded, got {outcome:?}");
        };
        assert_eq!(cost, 3.0, "the crossing call's cost is included");

        let events = world.sink.events();
        assert_eq!(llm_request_count(&events), 2, "no request after the trip");
        assert_eq!(
            world.tool.dispatches().lock().unwrap().len(),
            1,
            "the crossing response's tool call must never dispatch"
        );
        assert!(matches!(
            failed_kind(&events),
            Some(crate::events::FailureKind::BudgetExceeded)
        ));
        if let Err(violations) = check_invocation_trace(&events) {
            panic!("budget-exceeded trace not canonical: {violations:?}");
        }
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig {
            cases: 24, ..Default::default()
        })]

        /// Random usages × random budget: cost accounting is exact
        /// (the outcome's total equals the independent recomputation
        /// from the pricing table), `Completed` never exceeds the
        /// budget, and `BudgetExceeded` reaches or exceeds it by at
        /// most the crossing call.
        #[test]
        fn ceiling_and_accounting_invariants(
            seed: u64,
            turns in 1usize..=3,
            per_call in proptest::collection::vec((1_000u32..500_000, 0u32..100_000), 4),
            budget in 0.5f64..12.0,
        ) {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("sim runtime");
            runtime.block_on(async {
                let usages: Vec<TokenUsage> = per_call
                    .iter()
                    .take(turns + 1)
                    .map(|(i, o)| usage(*i, *o))
                    .collect();
                let world = SimWorld::with_pricing(seed, budget, sim_pricing()).await;
                for k in 0..turns {
                    world.tool.push_output(ToolResult::ok(format!("out-{k}")));
                }
                let llm = FixtureClient::new();
                load_fixture(&llm, &priced_script(turns, &usages));

                let outcome = world.run(&llm).await.expect("run");
                let events = world.sink.events();
                let k = llm_request_count(&events);
                let spent: f64 = usages[..k].iter().map(cost_of).sum();
                for dispatched in 0..k {
                    let before: f64 = usages[..dispatched].iter().map(cost_of).sum();
                    assert!(
                        before < budget,
                        "call {dispatched} dispatched after the budget was reached: \
                         {before} >= {budget}"
                    );
                }

                match outcome {
                    InvocationOutcome::Completed { .. } => {
                        assert_eq!(k, turns + 1, "completed runs make every call");
                        assert!(spent <= budget, "completed run overspent: {spent} > {budget}");
                    }
                    InvocationOutcome::BudgetExceeded { cost, .. } => {
                        assert_eq!(cost, spent, "outcome total must equal the recomputation");
                        assert!(cost >= budget, "trip below the budget: {cost} < {budget}");
                        let before: f64 = usages[..k - 1].iter().map(cost_of).sum();
                        assert!(
                            before <= budget,
                            "should have tripped a call earlier: {before} > {budget}"
                        );
                        if let Err(violations) = check_invocation_trace(&events) {
                            panic!("trace not canonical: {violations:?}");
                        }
                    }
                    InvocationOutcome::Suspended { .. }
                    | InvocationOutcome::Unstarted { .. }
                    | InvocationOutcome::Deferred { .. } => {
                        panic!("unexpected suspend or deferral in budget-accounting run");
                    }
                }
            });
        }

        /// Finding 1, closed as a property: a crash at any
        /// recoverable point must not reset the accumulator — the
        /// resumed run trips at exactly the reference's total.
        ///
        /// The server-request counts (#831) are deliberately not part of
        /// this: they are attempt-scoped, living on the run's sampling
        /// channel, and a resumed run is handed none because it cannot
        /// service server-initiated requests (ADR-0018 §5). They reset on
        /// resume with nothing to reconstitute; the spend does not.
        #[test]
        fn budget_accumulates_across_resume(
            seed: u64,
            turns in 2usize..=3,
            span in 0usize..4,
            span_first: bool,
        ) {
            proptest::prop_assume!(span < 2 * turns);
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("sim runtime");
            runtime.block_on(async {
                // Every call costs $1.50; the budget admits all but
                // the final llm call, which crosses it.
                let usages = vec![usage(100_000, 10_000); turns + 1];
                let budget = 1.5 * (turns as f64 + 1.0) - 0.1;
                let expected_cost = 1.5 * (turns as f64 + 1.0);

                // Reference: uninterrupted.
                let reference = SimWorld::with_pricing(seed, budget, sim_pricing()).await;
                for k in 0..turns {
                    reference.tool.push_output(ToolResult::ok(format!("out-{k}")));
                }
                let llm = FixtureClient::new();
                load_fixture(&llm, &priced_script(turns, &usages));
                let ref_outcome = reference.run(&llm).await.expect("reference");
                let InvocationOutcome::BudgetExceeded { cost: ref_cost, .. } = ref_outcome else {
                    panic!("reference must trip, got {ref_outcome:?}");
                };
                assert_eq!(ref_cost, expected_cost);

                // Interrupted at a recoverable point, then resumed.
                let world = SimWorld::with_pricing(seed, budget, sim_pricing()).await;
                for k in 0..turns {
                    world.tool.push_output(ToolResult::ok(format!("out-{k}")));
                }
                let fault = 1 + 3 * span + if span_first { 0 } else { 2 };
                world.sink.fail_publish_at(fault);
                let llm = FixtureClient::new();
                let responses = priced_script(turns, &usages);
                load_fixture(&llm, &responses);
                world.run(&llm).await.expect_err("must crash");

                let inv = world.invocation_id().to_string();
                let consumed = world
                    .store
                    .list_llm_dispatches_for_invocation(&inv)
                    .await
                    .unwrap()
                    .iter()
                    .filter(|r| r.status == crate::worker::store::DispatchStatus::Completed)
                    .count();
                let resume_llm = FixtureClient::new();
                load_fixture(&resume_llm, &responses[consumed..]);
                let outcome = world.resume(&resume_llm).await.expect("resume");
                let InvocationOutcome::BudgetExceeded { cost, .. } = outcome else {
                    panic!("resumed run must trip like the reference, got {outcome:?}");
                };
                assert_eq!(
                    cost, ref_cost,
                    "resume reset or double-counted the accumulator"
                );
                assert_eq!(world.tool.dispatches().lock().unwrap().len(), turns);
            });
        }
    }
}

#[cfg(test)]
mod soak {
    //! Slice 7: everything, in volume.
    //!
    //! One seeded lifecycle driver composes the whole net: random
    //! scripts (plain tool turns, error-result tools, unknown-tool
    //! turns that take the synthetic-error path, LLM provider
    //! errors), real pricing with budgets that sometimes trip, and up
    //! to two crash/resume cycles at random publish indices. The
    //! checks are deliberately *universal invariants* — things that
    //! must hold on every path without the checker predicting the
    //! path, so it never becomes a second implementation:
    //!
    //! 1. Every crash segment is a canonical prefix; every resumed
    //!    segment is resume-canonical (prefix form if it crashed
    //!    again); at most one terminal event across the whole life.
    //! 2. Every logical tool call executes at most once, ever.
    //! 3. The WAL cost triangle: each completed LLM row's stored
    //!    `cost_usd` equals the price recomputed from its stored
    //!    usage, and any terminal totals equal the rows' sum.
    //! 4. Every persisted state blob (rows and archived payloads)
    //!    passes the phase ↔ contents invariants.
    //! 5. The budget ceiling: `Completed` ⇒ cost ≤ budget;
    //!    `BudgetExceeded` ⇒ cost > budget.
    //!
    //! CI runs a fixed seed range; `just soak` scales iterations via
    //! `FQ_SOAK_ITERS` for deep local runs.

    use std::collections::{HashMap, HashSet};

    use super::resume_equivalence::load_fixture;
    use super::tests::{end_turn, sim_tool_call};
    use super::*;
    use crate::events::TokenUsage;
    use crate::llm::{ChatResponse, LlmError};
    use crate::pricing::ModelPricing;
    use crate::test_support::oracle::{
        check_invocation_trace_prefix, check_resume_trace, check_resume_trace_prefix,
    };
    use crate::worker::recovery::{RecoveryCategory, categorise};
    use crate::worker::store::DispatchStatus;

    fn xorshift(state: &mut u64) -> u64 {
        let mut x = *state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *state = x;
        x
    }

    fn pick(state: &mut u64, bound: u64) -> u64 {
        xorshift(state) % bound
    }

    fn sim_rates() -> ModelPricing {
        ModelPricing {
            input_per_million: 10.0,
            output_per_million: 50.0,
            cache_read_per_million: Some(1.0),
            cache_write_per_million: Some(12.5),
            cache_write_1h_per_million: None,
        }
    }

    fn sim_pricing() -> Arc<PricingTable> {
        let mut entries = HashMap::new();
        entries.insert("claude-sim".to_string(), sim_rates());
        Arc::new(PricingTable::from_map(entries))
    }

    #[derive(Debug)]
    struct Scenario {
        turns: usize,
        usages: Vec<TokenUsage>,
        /// Per tool turn: Some(false) = ok result, Some(true) =
        /// error result, None = unknown tool (synthetic error path).
        tool_kinds: Vec<Option<bool>>,
        llm_error_at: Option<usize>,
        budget: f64,
        /// Absolute (sink-lifetime) publish indices to fault, sorted.
        faults: Vec<usize>,
    }

    fn generate(seed: u64) -> Scenario {
        let mut rng = seed.max(1);
        let turns = pick(&mut rng, 4) as usize; // 0..=3
        let usages: Vec<TokenUsage> = (0..=turns)
            .map(|_| TokenUsage {
                input_tokens: 1_000 + pick(&mut rng, 400_000) as u32,
                output_tokens: pick(&mut rng, 80_000) as u32,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                cache_write_5m_tokens: None,
                cache_write_1h_tokens: None,
                reasoning_tokens: None,
            })
            .collect();
        let tool_kinds: Vec<Option<bool>> = (0..turns)
            .map(|_| match pick(&mut rng, 10) {
                0 => None,           // unknown tool
                1 | 2 => Some(true), // error result
                _ => Some(false),    // ok
            })
            .collect();
        let llm_error_at = if pick(&mut rng, 5) == 0 {
            Some(pick(&mut rng, (turns + 1) as u64) as usize)
        } else {
            None
        };
        // Budgets: mostly generous, sometimes guaranteed to trip.
        let max_cost: f64 = usages.iter().map(|u| sim_rates().calculate(u).2).sum();
        let budget = if pick(&mut rng, 3) == 0 {
            (max_cost * (pick(&mut rng, 80) as f64 + 10.0) / 100.0).max(0.01)
        } else {
            max_cost + 1.0
        };
        // Up to two faults inside the maximum possible trace.
        let ceiling = (6 * turns + 6) as u64;
        let mut faults: Vec<usize> = (0..pick(&mut rng, 3))
            .map(|_| pick(&mut rng, ceiling) as usize)
            .collect();
        faults.sort_unstable();
        faults.dedup();
        Scenario {
            turns,
            usages,
            tool_kinds,
            llm_error_at,
            budget,
            faults,
        }
    }

    fn build_responses(s: &Scenario) -> Vec<ChatResponse> {
        let mut responses = Vec::new();
        for k in 0..s.turns {
            let mut r = sim_tool_call(&format!("c{k}"));
            if s.tool_kinds[k].is_none() {
                for part in r.parts.iter_mut() {
                    if let crate::events::AssistantPart::ToolCall(call) = part {
                        call.tool_name = "ghost_tool".to_string();
                    }
                }
            }
            r.usage = s.usages[k];
            responses.push(r);
        }
        let mut last = end_turn("soak-done");
        last.usage = s.usages[s.turns];
        responses.push(last);
        responses
    }

    fn assert_no_violations(
        result: Result<(), Vec<crate::test_support::oracle::TraceViolation>>,
        what: &str,
        seed: u64,
    ) {
        if let Err(violations) = result {
            let lines: Vec<String> = violations.iter().map(|v| format!("  - {v}")).collect();
            panic!("{what} not canonical (seed {seed}):\n{}", lines.join("\n"));
        }
    }

    async fn check_wal_cost_triangle(world: &SimWorld, inv: &str, seed: u64) -> f64 {
        let rows = world
            .store
            .list_llm_dispatches_for_invocation(inv)
            .await
            .unwrap();
        let mut sum = 0.0;
        for row in rows
            .iter()
            .filter(|r| r.status == DispatchStatus::Completed && r.is_error != Some(true))
        {
            let response: ChatResponse =
                serde_json::from_str(row.response.as_deref().expect("completed row has response"))
                    .expect("stored response parses");
            let expected = sim_rates().calculate(&response.usage).2;
            let stored = row.cost_usd.unwrap_or(0.0);
            assert!(
                (stored - expected).abs() < 1e-12,
                "WAL cost {stored} != recomputed {expected} (seed {seed})"
            );
            sum += stored;
        }
        sum
    }

    async fn check_blobs(world: &SimWorld, seed: u64) {
        for event in world.sink.events() {
            if let EventPayload::InvocationArchived(p) = &event.payload {
                crate::worker::reducer::harness::validate_state_blob(&p.final_state_blob)
                    .unwrap_or_else(|e| panic!("archived blob invalid (seed {seed}): {e}"));
            }
        }
        for row in world.store.find_in_flight_invocations().await.unwrap() {
            crate::worker::reducer::harness::validate_state_blob(&row.state_blob)
                .unwrap_or_else(|e| panic!("in-flight blob invalid (seed {seed}): {e}"));
        }
    }

    /// Drive one full lifecycle from a seed; panic on any violated
    /// invariant. Returns a coarse label for coverage accounting.
    async fn run_scenario(seed: u64) -> &'static str {
        let s = generate(seed);
        let world = SimWorld::with_pricing(seed, s.budget, sim_pricing()).await;
        for (k, kind) in s.tool_kinds.iter().enumerate() {
            match kind {
                Some(false) => world.tool.push_output(ToolResult::ok(format!("out-{k}"))),
                Some(true) => world.tool.push_output(ToolResult {
                    output: format!("err-{k}"),
                    is_error: true,
                }),
                None => {} // unknown tool never reaches the registry
            }
        }
        let responses = build_responses(&s);

        let mut segment_starts = vec![0usize];
        let mut faults = s.faults.clone().into_iter();
        let mut next_fault = faults.next();
        if let Some(f) = next_fault {
            world.sink.fail_publish_at(f);
        }

        let llm = FixtureClient::new();
        if let Some(k) = s.llm_error_at {
            load_fixture(&llm, &responses[..k]);
            // A failing provider, not a throttling one: a rate limit is
            // a deferral since #278, and this soak is about failures.
            llm.push_error(LlmError::RequestFailed("sim: provider gave up".to_string()));
        } else {
            load_fixture(&llm, &responses);
        }

        let mut attempt = world.run(&llm).await;
        let label;

        loop {
            match attempt {
                Ok(outcome) => {
                    // Terminal via the normal path: ceiling + totals.
                    let inv = world.invocation_id().to_string();
                    let wal_sum = check_wal_cost_triangle(&world, &inv, seed).await;
                    match outcome {
                        InvocationOutcome::Completed { cost, .. } => {
                            assert!(
                                cost <= s.budget,
                                "overspend: cost {cost} > budget {} (seed {seed}, wal_sum \
                                 {wal_sum}, scenario {s:?})",
                                s.budget
                            );
                            assert!((cost - wal_sum).abs() < 1e-9, "seed {seed}");
                            label = "completed";
                        }
                        InvocationOutcome::BudgetExceeded { cost, .. } => {
                            assert!(
                                cost > s.budget,
                                "phantom trip: cost {cost} <= budget {} (seed {seed})",
                                s.budget
                            );
                            assert!((cost - wal_sum).abs() < 1e-9, "seed {seed}");
                            label = "budget_exceeded";
                        }
                        InvocationOutcome::Suspended { .. }
                        | InvocationOutcome::Unstarted { .. }
                        | InvocationOutcome::Deferred { .. } => {
                            panic!("unexpected suspend or deferral at seed {seed}");
                        }
                    }
                    break;
                }
                Err(ExecutorError::Bus(_)) => {
                    // Our injected crash. Segment bookkeeping, then
                    // recover by category.
                    let events = world.sink.events();
                    segment_starts.push(events.len());
                    let in_flight = world.store.find_in_flight_invocations().await.unwrap();
                    if in_flight.is_empty() {
                        // Crash at the triggered publish (or the row
                        // went terminal before the fault): if a
                        // terminal row exists the sweeper owns it.
                        let pending = world.store.list_archive_pending().await.unwrap();
                        label = if pending.is_empty() {
                            "no_residue"
                        } else {
                            "terminal_crash"
                        };
                        break;
                    }
                    let inv = in_flight[0].invocation_id.clone();
                    let tools = world
                        .store
                        .list_tool_dispatches_for_invocation(&inv)
                        .await
                        .unwrap();
                    let llms = world
                        .store
                        .list_llm_dispatches_for_invocation(&inv)
                        .await
                        .unwrap();
                    match categorise(&in_flight[0], &tools, &llms) {
                        RecoveryCategory::Ambiguous => {
                            let err = world
                                .runner
                                .resume(&world.agent, &FixtureClient::new(), world.invocation_id())
                                .await
                                .expect_err("ambiguous must refuse");
                            assert!(err.to_string().contains("ambiguous"), "seed {seed}");
                            label = "ambiguous_refused";
                            break;
                        }
                        RecoveryCategory::SafeResume | RecoveryCategory::SafeReplay => {
                            let consumed = llms
                                .iter()
                                .filter(|r| r.status == DispatchStatus::Completed)
                                .count();
                            let resume_llm = FixtureClient::new();
                            match s.llm_error_at {
                                Some(k) if consumed < k + 1 => {
                                    load_fixture(&resume_llm, &responses[consumed..k]);
                                    resume_llm.push_error(LlmError::RequestFailed(
                                        "sim: provider gave up".to_string(),
                                    ));
                                }
                                _ => load_fixture(&resume_llm, &responses[consumed..]),
                            }
                            next_fault = faults.next();
                            match next_fault {
                                Some(f) if f > world.sink.events().len() => {
                                    world.sink.fail_publish_at(f);
                                    attempt = world
                                        .runner
                                        .resume(&world.agent, &resume_llm, world.invocation_id())
                                        .await;
                                }
                                _ => {
                                    attempt =
                                        world.resume(&resume_llm).await.map(Ok).unwrap_or_else(Err);
                                }
                            }
                        }
                    }
                }
                Err(ExecutorError::Llm(_)) => {
                    // The scheduled provider error: terminal failed.
                    assert!(
                        s.llm_error_at.is_some(),
                        "unscheduled llm error (seed {seed})"
                    );
                    let failed = world
                        .sink
                        .events()
                        .iter()
                        .filter(|e| matches!(e.payload, EventPayload::Failed(_)))
                        .count();
                    assert!(failed >= 1, "no failed event (seed {seed})");
                    label = "llm_failed";
                    break;
                }
                Err(other) => panic!("unexpected error (seed {seed}): {other}"),
            }
        }

        // --- Universal invariants over the whole life. ---
        let events = world.sink.events();

        // Segment canonicality: the first segment is a run prefix;
        // later segments are resume traces. Only lives that ended
        // through the normal path (terminal outcome or provider
        // failure) demand completeness of their final segment —
        // crash-ended lives are all-prefix by construction.
        if segment_starts.last() != Some(&events.len()) {
            segment_starts.push(events.len());
        }
        let life_completed = matches!(label, "completed" | "budget_exceeded" | "llm_failed");
        for (i, pair) in segment_starts.windows(2).enumerate() {
            let segment = &events[pair[0]..pair[1]];
            let is_last = i + 2 == segment_starts.len();
            let result = match (i == 0, is_last && life_completed) {
                (true, true) => crate::test_support::oracle::check_invocation_trace(segment),
                (true, false) => check_invocation_trace_prefix(segment),
                (false, true) => check_resume_trace(segment),
                (false, false) => check_resume_trace_prefix(segment),
            };
            assert_no_violations(result, &format!("segment {i} ({label})"), seed);
        }

        // At most one terminal event, ever.
        let terminals = events
            .iter()
            .filter(|e| {
                matches!(
                    e.payload,
                    EventPayload::Completed(_) | EventPayload::Failed(_)
                )
            })
            .count();
        assert!(terminals <= 1, "{terminals} terminals (seed {seed})");

        // Each logical tool call executed at most once.
        let dispatches = world.tool.dispatches().lock().unwrap().clone();
        let mut seen = HashSet::new();
        for params in &dispatches {
            assert!(
                seen.insert(params.to_string()),
                "logical tool call ran twice: {params} (seed {seed})"
            );
        }

        // Every persisted blob still satisfies the state invariants.
        check_blobs(&world, seed).await;

        label
    }

    /// The CI tier: a fixed seed range, every invariant on.
    #[tokio::test]
    async fn soak_fixed_seed_range() {
        let iters: u64 = std::env::var("FQ_SOAK_ITERS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(48);
        let mut coverage: HashMap<&'static str, usize> = HashMap::new();
        for seed in 1..=iters {
            let label = run_scenario(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15)).await;
            *coverage.entry(label).or_default() += 1;
        }
        eprintln!("soak coverage over {iters} scenarios: {coverage:?}");
        // The fixed CI range must at least exercise the two dominant
        // classes; deep runs (just soak) cover the rest by volume.
        assert!(coverage.get("completed").copied().unwrap_or(0) > 0);
        assert!(coverage.len() >= 3, "coverage collapsed: {coverage:?}");
    }
}

#[cfg(test)]
mod host_notice_channel {
    //! The WAL-backed host→agent notice channel, held to the same
    //! replay-equivalence bar as the crash/drain suites. No test may
    //! rely on the oracle stripping notices without also proving that
    //! the resume producer fires.

    use super::resume_equivalence::{
        RunResult, assert_equivalent, load_fixture, queue_tool_outputs, run_reference, script,
        summary_of,
    };
    use super::tests::SIM_MODEL;
    use super::*;
    use crate::events::EventPayload;
    use crate::test_support::oracle::{check_resume_trace, observational_trace};

    const NOTICE_BODY: &str = "<host-notice>runtime resumed this invocation</host-notice>";

    /// Crash a two-turn run at span 2's boundary and return the world
    /// plus the crashed invocation's id (string and uuid forms) and the
    /// script, ready for a notice-carrying resume.
    async fn crashed_world(seed: u64, turns: usize) -> (SimWorld, String, uuid::Uuid) {
        let world = SimWorld::new(seed, 5.0).await;
        queue_tool_outputs(&world, turns);
        world.sink.fail_publish_at(1 + 3 * 2);
        let llm = FixtureClient::new();
        load_fixture(&llm, &script(turns));
        world.run(&llm).await.expect_err("crash at the boundary");

        let in_flight = world.store.find_in_flight_invocations().await.unwrap();
        assert_eq!(in_flight.len(), 1, "exactly one crashed invocation");
        let inv_str = in_flight[0].invocation_id.clone();
        let inv_id: uuid::Uuid = inv_str.parse().unwrap();
        (world, inv_str, inv_id)
    }

    fn notice_counts_per_request(events: &[crate::events::Event]) -> Vec<usize> {
        events
            .iter()
            .filter_map(|e| match &e.payload {
                EventPayload::LlmRequest(p) => Some(
                    p.messages
                        .iter()
                        .filter(|m| m.text().as_deref() == Some(NOTICE_BODY))
                        .count(),
                ),
                _ => None,
            })
            .collect()
    }

    fn fresh_runner(world: &SimWorld) -> ReducerRunner {
        let mut registry = ToolRegistry::new();
        registry.register_fixture(Arc::clone(&world.tool) as Arc<dyn Tool>);
        SimWorld::build_runner(
            &world.clock,
            &world.sink,
            &registry,
            &world.store,
            Arc::new(PricingTable::empty()),
            world.workspace.clone(),
        )
    }

    fn fresh_runner_and_agent_for_tool(world: &SimWorld, name: &str) -> (ReducerRunner, Agent) {
        let replacement = Arc::new(ScriptedTool::new(name));
        let mut registry = ToolRegistry::new();
        registry.register_fixture(replacement as Arc<dyn Tool>);
        let runner = SimWorld::build_runner(
            &world.clock,
            &world.sink,
            &registry,
            &world.store,
            Arc::new(PricingTable::empty()),
            world.workspace.clone(),
        );
        let agent = Agent::builder()
            .id("sim-agent")
            .model("claude-sim")
            .system_prompt("You are the sim agent.")
            .tools([name])
            .budget(5.0)
            .build()
            .unwrap();
        (runner, agent)
    }

    #[tokio::test]
    async fn changed_tools_inject_one_ordered_notice_from_the_persisted_request() {
        let responses = script(2);
        let world = SimWorld::new(157, 5.0).await;
        queue_tool_outputs(&world, 2);
        world
            .sink
            .drain_at_publish(1 + 3 * 2, world.runner.drain_signal());
        let llm = FixtureClient::new();
        load_fixture(&llm, &responses);
        assert!(matches!(
            world.run(&llm).await.expect("drain"),
            InvocationOutcome::Suspended { .. }
        ));
        let inv_id = world.invocation_id();
        let inv_str = inv_id.to_string();

        world.clock.ms.fetch_add(180_000, Ordering::SeqCst);
        let (runner, agent) = fresh_runner_and_agent_for_tool(&world, "replacement_tool");
        let resumed_llm = FixtureClient::new();
        resumed_llm.push_response(responses.last().unwrap().clone());
        runner.resume(&agent, &resumed_llm, inv_id).await.unwrap();

        let rows = world.store.list_host_notices(&inv_str).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].kind.as_str(), rows[0].seq), ("resume", 0));
        assert_eq!((rows[1].kind.as_str(), rows[1].seq), ("tools_changed", 1));
        assert!(rows[1].body.contains("Added: replacement_tool."));
        assert!(rows[1].body.contains("Removed: sim_tool."));
        assert!(world.sink.events().iter().any(|event| matches!(
            &event.payload,
            EventPayload::HostNotice(payload)
                if payload.kind == "tools_changed" && payload.body == rows[1].body
        )));
    }

    #[tokio::test]
    async fn double_drain_replays_first_tools_changed_notice_verbatim() {
        let responses = script(2);
        let world = SimWorld::new(158, 5.0).await;
        queue_tool_outputs(&world, 2);
        world
            .sink
            .drain_at_publish(1 + 3 * 2, world.runner.drain_signal());
        let llm = FixtureClient::new();
        load_fixture(&llm, &responses);
        assert!(matches!(
            world.run(&llm).await.unwrap(),
            InvocationOutcome::Suspended { .. }
        ));
        let inv_id = world.invocation_id();
        let inv_str = inv_id.to_string();

        world.sink.clear_drain();
        let (first_runner, first_agent) =
            fresh_runner_and_agent_for_tool(&world, "replacement_tool");
        first_runner.drain_signal().request();
        let first_llm = FixtureClient::new();
        first_llm.push_response(responses.last().unwrap().clone());
        assert!(matches!(
            first_runner
                .resume(&first_agent, &first_llm, inv_id)
                .await
                .unwrap(),
            InvocationOutcome::Suspended { .. }
        ));
        let first_body = world
            .store
            .list_host_notices(&inv_str)
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.kind == "tools_changed")
            .unwrap()
            .body;

        let (second_runner, second_agent) = fresh_runner_and_agent_for_tool(&world, "third_tool");
        let second_llm = FixtureClient::new();
        second_llm.push_response(responses.last().unwrap().clone());
        second_runner
            .resume(&second_agent, &second_llm, inv_id)
            .await
            .unwrap();
        assert!(second_llm.requests().iter().any(|request| {
            request
                .messages
                .iter()
                .any(|message| message.text().as_deref() == Some(first_body.as_str()))
        }));
        let tool_rows: Vec<_> = world
            .store
            .list_host_notices(&inv_str)
            .await
            .unwrap()
            .into_iter()
            .filter(|row| row.kind == "tools_changed")
            .collect();
        assert_eq!(tool_rows.len(), 2);
        assert_eq!(tool_rows[0].body, first_body);
        assert!(tool_rows[1].body.contains("Added: third_tool."));
    }

    #[tokio::test]
    async fn resumed_interruption_injects_one_coarse_notice() {
        let turns = 2;
        let responses = script(turns);
        let world = SimWorld::new(75, 5.0).await;
        queue_tool_outputs(&world, turns);
        world
            .sink
            .drain_at_publish(1 + 3 * 2, world.runner.drain_signal());
        let llm = FixtureClient::new();
        load_fixture(&llm, &responses);
        assert!(matches!(
            world.run(&llm).await.expect("drain"),
            InvocationOutcome::Suspended { .. }
        ));
        let inv_str = world.invocation_id().to_string();

        world.clock.ms.fetch_add(180_000, Ordering::SeqCst);
        let resumed_llm = FixtureClient::new();
        load_fixture(&resumed_llm, &responses[1..]);
        world
            .resume_on_fresh_binary(&resumed_llm)
            .await
            .expect("resume");

        let rows = world.store.list_host_notices(&inv_str).await.unwrap();
        assert!(!rows.iter().any(|row| row.kind == "tools_changed"));
        let resume_rows: Vec<_> = rows.iter().filter(|row| row.kind == "resume").collect();
        assert_eq!(resume_rows.len(), 1);
        assert!(resume_rows[0].body.contains("Approximately 3m passed"));
        let resume_events: Vec<_> = world
            .sink
            .events()
            .into_iter()
            .filter_map(|event| match event.payload {
                EventPayload::HostNotice(payload) if payload.kind == "resume" => Some(payload),
                _ => None,
            })
            .collect();
        assert_eq!(resume_events.len(), 1);
        assert_eq!(resume_events[0].body, resume_rows[0].body);

        // Crash recovery uses the same durable-state path as drain recovery.
        let (crashed, crashed_inv, _) = crashed_world(76, turns).await;
        crashed.clock.ms.fetch_add(180_000, Ordering::SeqCst);
        let crash_llm = FixtureClient::new();
        load_fixture(&crash_llm, &responses[1..]);
        crashed.resume(&crash_llm).await.expect("crash recovery");
        let crash_rows = crashed.store.list_host_notices(&crashed_inv).await.unwrap();
        assert_eq!(crash_rows.len(), 1);
        assert_eq!(crash_rows[0].kind, "resume");
        assert_eq!(crash_rows[0].body, resume_rows[0].body);
    }

    #[tokio::test]
    async fn double_drain_replays_first_resume_notice_verbatim() {
        let turns = 2;
        let responses = script(turns);
        let world = SimWorld::new(76, 5.0).await;
        queue_tool_outputs(&world, turns);
        world
            .sink
            .drain_at_publish(1 + 3 * 2, world.runner.drain_signal());
        let llm = FixtureClient::new();
        load_fixture(&llm, &responses);
        assert!(matches!(
            world.run(&llm).await.expect("first drain"),
            InvocationOutcome::Suspended { .. }
        ));
        let inv_id = world.invocation_id();
        let inv_str = inv_id.to_string();

        world.clock.ms.fetch_add(180_000, Ordering::SeqCst);
        world.sink.clear_drain();
        let first_resume = fresh_runner(&world);
        first_resume.drain_signal().request();
        let first_llm = FixtureClient::new();
        load_fixture(&first_llm, &responses[1..]);
        assert!(matches!(
            first_resume
                .resume(&world.agent, &first_llm, inv_id)
                .await
                .expect("second drain"),
            InvocationOutcome::Suspended { .. }
        ));
        let rows = world.store.list_host_notices(&inv_str).await.unwrap();
        assert_eq!(rows.len(), 1);
        let first_body = rows[0].body.clone();
        assert!(first_body.contains("Approximately 3m passed"));

        // A fresh render now says hours, so seeing the old minute string in
        // the next request proves replay used the persisted bytes.
        world.clock.ms.fetch_add(3_600_000, Ordering::SeqCst);
        let second_resume = fresh_runner(&world);
        let second_llm = FixtureClient::new();
        load_fixture(&second_llm, &responses[1..]);
        second_resume
            .resume(&world.agent, &second_llm, inv_id)
            .await
            .expect("second resume");
        let rows = world.store.list_host_notices(&inv_str).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].body, first_body);
        assert_ne!(rows[1].body, first_body);
        assert!(rows[1].body.contains("Approximately 1h 3m passed"));
        assert!(second_llm.requests().iter().any(|request| {
            request
                .messages
                .iter()
                .any(|message| message.text().as_deref() == Some(first_body.as_str()))
        }));
    }

    /// A notice queued for a crashed invocation and drained live by the
    /// resumed run: the WAL row lands keyed to the resumed step, the
    /// `host_notice` event opens the resumed leg (and the leg still
    /// satisfies the headless-resume grammar), the next request carries
    /// the body exactly once — and the combined run is observationally
    /// equivalent to the uninterrupted reference, which never saw a
    /// notice, because the oracle compares modulo host notices
    /// (#155 constraint c).
    #[tokio::test]
    async fn live_notice_on_resume_reaches_wal_event_and_request() {
        let turns = 2;
        let reference = run_reference(77, turns).await;
        let (world, inv_str, inv_id) = crashed_world(77, turns).await;
        let crash_prefix_len = world.sink.events().len();

        world.runner.queue_host_notice(inv_id, "test", NOTICE_BODY);

        // Span-2 crash: one model response was consumed pre-crash.
        let resume_llm = FixtureClient::new();
        load_fixture(&resume_llm, &script(turns)[1..]);
        let outcome = world.resume(&resume_llm).await.expect("resume");
        assert_eq!(summary_of(&outcome).as_deref(), Some("all-done"));

        // WAL: exactly one row, seq 0, recorded verbatim.
        let rows = world.store.list_host_notices(&inv_str).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].seq, rows[0].kind.as_str()), (0, "test"));
        assert_eq!(rows[0].body, NOTICE_BODY);
        assert!(
            rows.iter().all(|row| row.kind != "resume"),
            "an instant restart stays below the resume-notice threshold"
        );

        // Event trail: the resumed leg opens with the notice event and
        // still parses as a canonical headless resume.
        let events = world.sink.events();
        let resumed_leg = &events[crash_prefix_len..];
        match &resumed_leg[0].payload {
            EventPayload::HostNotice(p) => {
                assert_eq!((p.kind.as_str(), p.body.as_str()), ("test", NOTICE_BODY));
            }
            other => panic!("resumed leg must open with host_notice, got {other:?}"),
        }
        if let Err(violations) = check_resume_trace(resumed_leg) {
            panic!("resumed leg violates the grammar: {violations:?}");
        }

        // The conversation carries the notice exactly once from the
        // resumed request onward.
        let counts = notice_counts_per_request(&events);
        assert_eq!(
            counts.last(),
            Some(&1),
            "final request carries the notice exactly once: {counts:?}"
        );

        let resumed = RunResult {
            observed: observational_trace(&events),
            summary: summary_of(&outcome),
            dispatches: world.tool.dispatches().lock().unwrap().clone(),
        };
        assert_equivalent(&reference, &resumed, "notice on resume");
    }

    /// The landmine case (#155 constraint a): a crash *between* the
    /// notice's WAL write and the step that would carry it. The queue
    /// is gone — only the WAL can deliver it now. The next resume must
    /// carry the recorded row into its first live step (no duplicate
    /// row, no re-emit), and the conversation must end up identical to
    /// the single-crash case.
    /// Reasoning must survive a crash.
    ///
    /// It lives in the reducer's state blob, which round-trips through
    /// the WAL as JSON, so a resumed invocation rebuilds its conversation
    /// from storage rather than memory. If reasoning were lost there, the
    /// model would silently re-derive from a weaker base after every
    /// restart — exactly the failure #437 exists to fix, reintroduced by
    /// the recovery path.
    ///
    /// The scripted fixtures carry a reasoning part (see `sim_reasoning`),
    /// so the whole verification net exercises this; the assertion here is
    /// what stops the fixture quietly losing it and the net going green
    /// on nothing.
    #[tokio::test]
    async fn reasoning_survives_a_crash_and_resume() {
        let turns = 2;
        let (world, _inv_str, inv_id) = crashed_world(79, turns).await;

        let resume_llm = FixtureClient::new();
        load_fixture(&resume_llm, &script(turns)[1..]);
        world.resume(&resume_llm).await.expect("resume");

        // The request the resumed leg sent must replay the pre-crash
        // assistant turn *including* its reasoning.
        let requests = resume_llm.requests();
        let replayed: Vec<&crate::events::Reasoning> = requests
            .iter()
            .flat_map(|r| r.messages.iter())
            .filter_map(|m| match m {
                crate::events::Message::Assistant { parts } => Some(parts),
                _ => None,
            })
            .flatten()
            .filter_map(|p| match p {
                crate::events::AssistantPart::Reasoning(r) => Some(r),
                _ => None,
            })
            .collect();

        assert!(
            !replayed.is_empty(),
            "a resumed invocation must replay the reasoning it recorded before the crash"
        );
        assert!(
            replayed.iter().all(|r| r.model == SIM_MODEL),
            "reasoning must keep its model tag across the WAL round trip, or the \
             cross-model strip silently stops working"
        );
        assert!(
            replayed.iter().any(|r| matches!(
                &r.content,
                crate::events::ReasoningContent::Plain { text } if text.contains("deciding to run step")
            )),
            "the reasoning text itself must survive, not just the part"
        );

        let _ = inv_id;
    }

    #[tokio::test]
    async fn notice_recorded_by_a_crashed_incarnation_still_reaches_the_conversation() {
        let turns = 2;
        let reference = run_reference(78, turns).await;
        let (world, inv_str, inv_id) = crashed_world(78, turns).await;

        world.runner.queue_host_notice(inv_id, "test", NOTICE_BODY);

        // The resumed leg's first publish is the notice event, which
        // follows the WAL insert — failing it lands the crash exactly
        // between the two. `SimWorld::resume` clears faults, so drive
        // the runner directly.
        world.sink.fail_publish_at(world.sink.events().len());
        let mid_llm = FixtureClient::new();
        load_fixture(&mid_llm, &script(turns)[1..]);
        world
            .runner
            .resume(&world.agent, &mid_llm, inv_id)
            .await
            .expect_err("crash between the WAL write and the step");

        // The row is durable; the queue is empty.
        let rows = world.store.list_host_notices(&inv_str).await.unwrap();
        assert_eq!(rows.len(), 1, "row written before the crash");

        let resume_llm = FixtureClient::new();
        load_fixture(&resume_llm, &script(turns)[1..]);
        let outcome = world.resume(&resume_llm).await.expect("second resume");
        assert_eq!(summary_of(&outcome).as_deref(), Some("all-done"));

        // Still exactly one row — the recorded notice was carried, not
        // re-inserted (a re-insert would violate the primary key).
        let rows = world.store.list_host_notices(&inv_str).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].body, NOTICE_BODY);

        // No host_notice re-emit for a recorded row: the WAL, not the
        // event trail, is the channel's source of truth.
        let events = world.sink.events();
        let notice_events = events
            .iter()
            .filter(|e| matches!(e.payload, EventPayload::HostNotice(_)))
            .count();
        assert_eq!(notice_events, 0, "recorded rows are not re-emitted");

        let counts = notice_counts_per_request(&events);
        assert_eq!(
            counts.last(),
            Some(&1),
            "final request carries the notice exactly once: {counts:?}"
        );

        let resumed = RunResult {
            observed: observational_trace(&events),
            summary: summary_of(&outcome),
            dispatches: world.tool.dispatches().lock().unwrap().clone(),
        };
        assert_equivalent(&reference, &resumed, "notice across a double crash");
    }

    /// A delivered context-pressure notice seeds the one-shot latch on
    /// resume, so subsequent over-threshold turns cannot produce a second
    /// row or event for the invocation.
    #[tokio::test]
    async fn context_pressure_notice_stays_one_shot_across_resume() {
        let turns = 2;
        let mut pricing = PricingTable::empty();
        pricing.insert_context_window(SIM_MODEL, 100);
        let world = SimWorld::with_pricing(159, 5.0, Arc::new(pricing)).await;
        queue_tool_outputs(&world, turns);

        // The scripted response reports 100 input tokens and queues the
        // warning. Its next boundary persists and publishes the notice;
        // crash on the following llm.request publication.
        world.sink.fail_publish_at(1 + 3 * 2 + 1);
        let llm = FixtureClient::new();
        load_fixture(&llm, &script(turns));
        world
            .run(&llm)
            .await
            .expect_err("crash after notice delivery");

        let in_flight = world.store.find_in_flight_invocations().await.unwrap();
        assert_eq!(in_flight.len(), 1);
        let inv_str = in_flight[0].invocation_id.clone();
        let inv_id: uuid::Uuid = inv_str.parse().unwrap();
        let rows = world.store.list_host_notices(&inv_str).await.unwrap();
        assert_eq!(rows.len(), 1, "pressure notice was delivered before crash");
        assert_eq!(rows[0].kind, "context_pressure");

        let resume_llm = FixtureClient::new();
        load_fixture(&resume_llm, &script(turns)[1..]);
        world.resume(&resume_llm).await.expect("resume completes");

        let rows = world.store.list_host_notices(&inv_str).await.unwrap();
        assert_eq!(rows.len(), 1, "WAL-derived latch prevents a second row");
        let notice_events = world
            .sink
            .events()
            .iter()
            .filter(|event| matches!(event.payload, EventPayload::HostNotice(_)))
            .count();
        assert_eq!(notice_events, 1, "exactly one pressure event is published");

        let expected = format!(
            "{}{}</host-notice>",
            crate::events::HOST_NOTICE_SENTINEL,
            crate::worker::introspection::CONTEXT_PRESSURE_WARNING
        );
        for request in resume_llm.requests() {
            let occurrences = request
                .messages
                .iter()
                .filter(|message| message.text().as_deref() == Some(expected.as_str()))
                .count();
            assert_eq!(occurrences, 1, "replayed notice occurs once per request");
        }
        let _ = inv_id;
    }
}

mod drain_equivalence {
    //! ADR-0027 PR-1: a drain requested at a step boundary suspends the
    //! invocation with its state already checkpointed, and the next
    //! binary's recovery resumes it. Held to the same bar as the crash
    //! DST (`crash_dst`) / `resume_equivalence`: at every drain point we
    //! assert (a) the suspend prefix is a canonical trace prefix, (b) the
    //! WAL categorises the suspend as cleanly resumable — **never
    //! `Ambiguous`** (the load-bearing safety property: a drain always
    //! lands at a resumable boundary), (c) the resume leg is a valid
    //! headless resume, (d) the tool runs at most once per logical call
    //! across drain+resume, and (e) the suspended-then-resumed run is
    //! observationally identical to the uninterrupted reference. Proven
    //! for a fixed script exhaustively and over random seeds/scripts.
    //!
    //! The drain rides the same shared-sink publish counter the crash
    //! tests use, but gracefully: `drain_at_publish` lets the publish
    //! succeed and the loop suspends at its next step boundary. The
    //! resume leg runs on a *fresh* runner — the "next binary" — because
    //! a `DrainSignal` is monotonic.

    use super::crash_dst::{completed_llm_turns, wal_category};
    use super::resume_equivalence::{
        RunResult, assert_equivalent, load_fixture, queue_tool_outputs, run_reference, script,
        summary_of,
    };
    use super::*;
    use crate::test_support::oracle::{
        check_invocation_trace, check_invocation_trace_prefix, check_resume_trace,
        observational_trace,
    };
    use crate::worker::recovery::RecoveryCategory;

    /// Drain at the first publish of `boundary_span`, assert the full
    /// suspend/resume invariant stack, then resume on a fresh binary with
    /// exactly the LLM turns the WAL says are still outstanding. Returns
    /// the combined-run result for the observational-equivalence check.
    async fn run_drained(seed: u64, turns: usize, boundary_span: usize) -> RunResult {
        let world = SimWorld::new(seed, 5.0).await;
        queue_tool_outputs(&world, turns);
        let responses = script(turns);

        // Graceful drain at the span boundary: the publish still
        // succeeds (unlike a crash) and the loop suspends at the next
        // step boundary.
        world
            .sink
            .drain_at_publish(1 + 3 * boundary_span, world.runner.drain_signal());
        let llm = FixtureClient::new();
        load_fixture(&llm, &responses);
        let outcome = world.run(&llm).await.expect("drained run returns Ok");
        assert!(
            matches!(outcome, InvocationOutcome::Suspended { .. }),
            "expected Suspended at span {boundary_span}, got {outcome:?}"
        );

        // (a) The captured prefix is a canonical trace prefix — the run
        // did nothing illegal before suspending.
        let prefix = world.sink.events();
        if let Err(violations) = check_invocation_trace_prefix(&prefix) {
            panic!("suspend prefix not canonical (span {boundary_span}): {violations:?}");
        }
        // Non-terminal: the row stays in-flight for recovery to resume.
        let in_flight = world.store.find_in_flight_invocations().await.unwrap();
        assert_eq!(
            in_flight.len(),
            1,
            "a suspended invocation must stay in-flight (span {boundary_span})"
        );
        // (b) The load-bearing safety property: a drain suspends at a
        // cleanly-resumable boundary, never `Ambiguous`.
        let inv = world.invocation_id().to_string();
        let category = wal_category(&world, &inv).await;
        assert!(
            matches!(
                category,
                RecoveryCategory::SafeResume | RecoveryCategory::SafeReplay
            ),
            "a drain-suspend must categorise SafeResume/SafeReplay, got {category:?} \
             (span {boundary_span})"
        );
        let prefix_len = prefix.len();

        // Resume on a fresh binary with the not-yet-consumed turns — the
        // WAL is the source of truth for how many LLM turns completed.
        let consumed = completed_llm_turns(&world, &inv).await;
        let resume_llm = FixtureClient::new();
        load_fixture(&resume_llm, &responses[consumed..]);
        let outcome = world
            .resume_on_fresh_binary(&resume_llm)
            .await
            .expect("fresh-binary resume completes");

        // (c) The resume leg is a valid headless resume: starts mid-
        // stream (no re-`triggered`) and runs to one terminal + archived.
        let all_events = world.sink.events();
        if let Err(violations) = check_resume_trace(&all_events[prefix_len..]) {
            panic!("resume leg not a valid headless resume (span {boundary_span}): {violations:?}");
        }
        // (d) At most once per logical tool call across drain+resume.
        assert_eq!(
            world.tool.dispatches().lock().unwrap().len(),
            turns,
            "each logical tool call must run exactly once across drain+resume (span {boundary_span})"
        );

        RunResult {
            observed: observational_trace(&all_events),
            summary: summary_of(&outcome),
            dispatches: world.tool.dispatches().lock().unwrap().clone(),
        }
    }

    /// Every interior step boundary of a fixed two-tool-turn script,
    /// exhaustively: drain there and match the uninterrupted reference
    /// (plus the invariant stack asserted inside `run_drained`).
    #[tokio::test]
    async fn every_drain_boundary_of_a_fixed_script_is_equivalent() {
        let turns = 2;
        let reference = run_reference(1234, turns).await;
        // Interior boundaries only: draining during the *final* step
        // lets it complete rather than suspend, so stop before it.
        for boundary_span in 0..(2 * turns) {
            let drained = run_drained(1234, turns, boundary_span).await;
            assert_equivalent(&reference, &drained, &format!("drain span {boundary_span}"));
        }
    }

    /// **A drain before the first WAL write leaves the whole run to the
    /// next binary (#974).** The boundaries above all follow a WAL
    /// write. Publish 0 is `triggered`, the last thing the runner does
    /// before its step loop, so a drain armed there is seen at the loop's
    /// first boundary, before the first `upsert_invocation_state`.
    /// Nothing durable exists at that point: recovery resumes from
    /// `invocation_state` rows, and there is none. So the run must not
    /// say otherwise (`Suspended` promises recovery a row to resume), and
    /// the work must come back whole: the trigger, redelivered to the
    /// next binary, runs from the start on a fresh runner over the same
    /// store, once, and that run is observationally the uninterrupted
    /// one. The redelivery itself is the dispatcher's, and its tests
    /// have it (`dispatcher/boundary_stop_tests.rs`).
    #[tokio::test]
    async fn a_drain_before_the_first_wal_write_leaves_the_whole_run_to_the_next_binary() {
        let turns = 2;
        let reference = run_reference(1234, turns).await;
        let world = SimWorld::new(1234, 5.0).await;
        queue_tool_outputs(&world, turns);
        world.sink.drain_at_publish(0, world.runner.drain_signal());
        let unasked = FixtureClient::new();
        load_fixture(&unasked, &script(turns));
        let outcome = world.run(&unasked).await.expect("a drained run returns Ok");

        let drained = world.invocation_id().to_string();
        let in_flight = world.store.find_in_flight_invocations().await.unwrap();
        assert!(
            in_flight.is_empty(),
            "nothing was written to resume: {in_flight:?}"
        );
        assert!(
            world
                .store
                .get_invocation_state(&drained)
                .await
                .unwrap()
                .is_none(),
            "the drain landed before the first WAL write"
        );
        assert!(
            !matches!(outcome, InvocationOutcome::Suspended { .. }),
            "`Suspended` promises recovery a row to resume, and there is none: {outcome:?}"
        );
        assert!(
            matches!(
                outcome,
                InvocationOutcome::Unstarted {
                    stopped_by: crate::worker::BoundaryStop::Drain,
                    ..
                }
            ),
            "a drain before the first WAL write is `Unstarted`: {outcome:?}"
        );
        assert!(
            unasked.requests().is_empty(),
            "the drained run took no step"
        );
        assert!(world.tool.dispatches().lock().unwrap().is_empty());
        let prefix = world.sink.events();
        if let Err(violations) = check_invocation_trace_prefix(&prefix) {
            panic!("the drained run's trace is not a canonical prefix: {violations:?}");
        }

        // The next binary: the redelivered trigger, run from the start. It
        // runs on its own clock. The run's start time is in its trace (the
        // step-0 preamble's timestamp), so the next binary is given the
        // reference's clock, and the comparison below is exact rather than
        // the drained run's clock reads shifting every timestamp after it.
        let mut registry = ToolRegistry::new();
        registry.register_fixture(Arc::clone(&world.tool) as Arc<dyn Tool>);
        let next = SimWorld::build_runner(
            &Arc::new(SimClock::new(1234)),
            &world.sink,
            &registry,
            &world.store,
            Arc::new(PricingTable::empty()),
            world.workspace.clone(),
        );
        let llm = FixtureClient::new();
        load_fixture(&llm, &script(turns));
        let outcome = next
            .run(
                &world.agent,
                &llm,
                TriggerSource::Manual,
                None,
                json!("sim-go"),
            )
            .await
            .expect("the next binary's run");
        let rerun = world.sink.events()[prefix.len()..].to_vec();
        if let Err(violations) = check_invocation_trace(&rerun) {
            panic!("the next binary's run is not a whole trace: {violations:?}");
        }
        let rerun = RunResult {
            observed: observational_trace(&rerun),
            summary: summary_of(&outcome),
            dispatches: world.tool.dispatches().lock().unwrap().clone(),
        };
        assert_equivalent(&reference, &rerun, "the next binary's run");
        assert!(
            world
                .store
                .find_in_flight_invocations()
                .await
                .unwrap()
                .is_empty(),
            "the run completed and nothing is left in flight"
        );
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig {
            cases: 24, ..Default::default()
        })]

        /// Random scripts × random interior boundaries × random seeds:
        /// the drained-and-resumed run holds the full invariant stack
        /// (asserted in `run_drained`) and is observationally identical
        /// to the uninterrupted one.
        #[test]
        fn drained_runs_are_observationally_equivalent(
            seed: u64,
            turns in 1usize..=3,
            boundary_span in 0usize..6,
        ) {
            // Interior boundaries only (draining the final step completes).
            proptest::prop_assume!(boundary_span < 2 * turns);
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("sim runtime");
            runtime.block_on(async {
                let reference = run_reference(seed, turns).await;
                let drained = run_drained(seed, turns, boundary_span).await;
                assert_equivalent(
                    &reference,
                    &drained,
                    &format!("seed {seed}, turns {turns}, drain span {boundary_span}"),
                );
            });
        }
    }
}

/// Parallel-workers Phase 2: N invocations concurrently through the
/// one shared runner, validated by the partitioned oracle
/// (per-invocation grammar + Triggered roots + the D1 overlap gauge)
/// and the cross-invocation conservation/isolation invariants
/// (E2/E3/E4) from the plan's verification design.
#[cfg(test)]
mod concurrency {
    use std::collections::HashMap;

    use super::tests::{end_turn, sim_tool_call_with};
    use super::*;
    use crate::events::EventPayload;
    use crate::test_support::oracle;
    use crate::worker::workspace::PerInvocationWorkspace;

    /// Script for ordinal `i`: `len` tool spans whose `path` parameter
    /// targets `${workspace}` (so recorded dispatches attribute to the
    /// invocation's own directory), then an end turn. `from` offsets
    /// the call ids so a continuation script never collides with the
    /// WAL rows of already-completed spans.
    fn script_for(i: usize, from: usize, len: usize) -> FixtureClient {
        let llm = FixtureClient::new();
        for k in from..from + len {
            llm.push_response(sim_tool_call_with(
                &format!("i{i}c{k}"),
                json!({
                    "step": format!("{i}-{k}"),
                    "path": format!("${{workspace}}/out-{k}.txt"),
                }),
            ));
        }
        llm.push_response(end_turn(&format!("done-{i}")));
        llm
    }

    /// Map invocation id → ordinal via the `{"sim": ordinal}` trigger
    /// payload each `run_many` invocation carries in its Triggered root.
    fn ordinals_by_invocation(events: &[Event]) -> HashMap<uuid::Uuid, usize> {
        events
            .iter()
            .filter_map(|e| match &e.payload {
                EventPayload::Triggered(t) => Some((
                    e.envelope.invocation_id,
                    t.trigger_payload["sim"].as_u64().expect("sim ordinal") as usize,
                )),
                _ => None,
            })
            .collect()
    }

    /// Happy path: N invocations with distinct script lengths, each in
    /// its own provisioned workspace. Every arc passes the unchanged
    /// grammar; dispatches conserve per invocation and never touch a
    /// sibling's directory; terminal workspaces are reclaimed.
    #[tokio::test]
    async fn concurrent_happy_path_passes_the_partitioned_oracle() {
        let root = tempfile::tempdir().expect("workspace root");
        let provider = Arc::new(PerInvocationWorkspace::new(root.path().to_path_buf()));
        let world = SimWorld::with_workspace(11, 50.0, provider).await;

        let lens = [1usize, 2, 3];
        let scripts = lens
            .iter()
            .enumerate()
            .map(|(i, &len)| script_for(i, 0, len))
            .collect();
        let outcomes = world.run_many(scripts).await;
        for outcome in &outcomes {
            assert!(
                matches!(outcome, Ok(InvocationOutcome::Completed { .. })),
                "expected Completed, got {outcome:?}"
            );
        }

        let events = world.sink.events();
        oracle::assert_valid_concurrent_trace(&events, lens.len());

        let ordinals = ordinals_by_invocation(&events);
        assert_eq!(ordinals.len(), lens.len(), "one arc per invocation");

        let dispatches = world.tool.dispatches().lock().unwrap().clone();
        assert_eq!(
            dispatches.len(),
            lens.iter().sum::<usize>(),
            "global tool-dispatch conservation"
        );
        for (id, ordinal) in &ordinals {
            let row = world
                .store
                .get_invocation_state(&id.to_string())
                .await
                .expect("state row query")
                .expect("state row");
            let ws = row.workspace_ref.expect("workspace_ref persisted");
            assert!(
                ws.ends_with(&id.to_string()),
                "workspace dir is named by the invocation id"
            );
            let own = dispatches
                .iter()
                .filter(|p| p["path"].as_str().unwrap_or("").starts_with(&ws))
                .count();
            assert_eq!(
                own, lens[*ordinal],
                "invocation {id}: every dispatch lands in its own workspace, \
                 and exactly as many as its script issued"
            );
            assert!(
                !std::path::Path::new(&ws).exists(),
                "terminal invocation's workspace is reclaimed"
            );
        }
    }

    /// Graceful drain with N in flight: every invocation suspends at a
    /// step boundary (or had already completed), suspended workspaces
    /// survive, and a fresh binary resumes each exactly once to
    /// completion with per-invocation continuation scripts sized from
    /// the WAL.
    #[tokio::test]
    async fn concurrent_drain_suspends_all_and_resume_completes_each() {
        let root = tempfile::tempdir().expect("workspace root");
        let provider = Arc::new(PerInvocationWorkspace::new(root.path().to_path_buf()));
        let world = SimWorld::with_workspace(13, 50.0, provider).await;

        let len = 3usize;
        // Arm the drain early: the publish still succeeds, and every
        // in-flight invocation observes the (global) signal at its own
        // next step boundary.
        world.sink.drain_at_publish(4, world.runner.drain_signal());

        let scripts = (0..3).map(|i| script_for(i, 0, len)).collect();
        let outcomes = world.run_many(scripts).await;
        let mut suspended: Vec<uuid::Uuid> = Vec::new();
        for outcome in &outcomes {
            match outcome {
                Ok(InvocationOutcome::Suspended { invocation_id }) => {
                    suspended.push(*invocation_id)
                }
                Ok(InvocationOutcome::Completed { .. }) => {}
                other => panic!("expected Suspended or Completed, got {other:?}"),
            }
        }
        assert!(
            !suspended.is_empty(),
            "an early drain must suspend at least one invocation"
        );

        // Mid-drain the trace is a set of canonical prefixes.
        oracle::assert_valid_concurrent_trace_prefix(&world.sink.events(), 3);

        // Suspended workspaces persist across the "restart".
        let ordinals = ordinals_by_invocation(&world.sink.events());
        let mut refs: HashMap<uuid::Uuid, String> = HashMap::new();
        for id in &suspended {
            let row = world
                .store
                .get_invocation_state(&id.to_string())
                .await
                .expect("state row query")
                .expect("state row");
            let ws = row.workspace_ref.expect("workspace_ref persisted");
            assert!(
                std::path::Path::new(&ws).exists(),
                "suspended invocation keeps its workspace"
            );
            refs.insert(*id, ws);
        }

        // Continuation scripts sized from each invocation's own WAL.
        let mut continuations: HashMap<uuid::Uuid, FixtureClient> = HashMap::new();
        for id in &suspended {
            let done = super::crash_dst::completed_llm_turns(&world, &id.to_string()).await;
            let ordinal = ordinals[id];
            // `done` counts completed LLM turns; each tool span is one
            // turn, the end turn is one more. Remaining spans resume
            // at call-id offset `done`.
            let remaining = len.saturating_sub(done);
            continuations.insert(*id, script_for(ordinal, done, remaining));
        }
        let resumed = world.resume_all_on_fresh_binary(continuations).await;
        assert_eq!(
            resumed.len(),
            suspended.len(),
            "each suspended invocation resumes once"
        );
        for (id, outcome) in &resumed {
            assert!(
                matches!(outcome, Ok(InvocationOutcome::Completed { .. })),
                "invocation {id}: expected Completed after resume, got {outcome:?}"
            );
            assert!(
                !std::path::Path::new(&refs[id]).exists(),
                "invocation {id}: workspace reclaimed after terminal resume"
            );
        }

        // The combined pre-drain + post-resume trace: every arc is a
        // full canonical trace again.
        oracle::assert_valid_concurrent_trace(&world.sink.events(), 3);
    }

    /// A publish fault pinned to one invocation's own publish count:
    /// exactly one invocation crashes, its siblings complete
    /// untouched, and resume brings the crashed one to completion.
    #[tokio::test]
    async fn concurrent_crash_isolates_to_one_invocation() {
        let world = SimWorld::new(17, 50.0).await;
        let len = 2usize;
        world.sink.fail_publish_at_invocation_count(3);

        let scripts = (0..2).map(|i| script_for(i, 0, len)).collect();
        let outcomes = world.run_many(scripts).await;
        let crashed: Vec<usize> = outcomes
            .iter()
            .enumerate()
            .filter_map(|(i, o)| o.is_err().then_some(i))
            .collect();
        assert_eq!(
            crashed.len(),
            1,
            "the per-invocation fault crashes exactly one invocation: {outcomes:?}"
        );

        let events_at_crash = world.sink.events().len();
        oracle::assert_valid_concurrent_trace_prefix(&world.sink.events(), 2);

        let in_flight = world
            .store
            .find_in_flight_invocations()
            .await
            .expect("query in-flight");
        assert_eq!(in_flight.len(), 1, "one crashed invocation to recover");
        let id: uuid::Uuid = in_flight[0].invocation_id.parse().expect("id parses");
        let ordinal = ordinals_by_invocation(&world.sink.events())[&id];

        let done = super::crash_dst::completed_llm_turns(&world, &id.to_string()).await;
        let remaining = len.saturating_sub(done);
        let mut continuation = HashMap::new();
        continuation.insert(id, script_for(ordinal, done, remaining));
        let resumed = world.resume_all_on_fresh_binary(continuation).await;
        assert_eq!(resumed.len(), 1);
        assert!(
            matches!(resumed[0].1, Ok(InvocationOutcome::Completed { .. })),
            "crashed invocation completes on resume: {:?}",
            resumed[0].1
        );

        // A crash can land mid-triple, so the crashed arc's combined
        // trace is validated in two segments — pre-crash as a prefix,
        // the continuation with the resume grammar (headless, runs to
        // terminal) — exactly as the single-invocation crash DST does.
        // The untouched sibling must still be one full canonical arc.
        let events = world.sink.events();
        let crashed_pre: Vec<Event> = events[..events_at_crash]
            .iter()
            .filter(|e| e.envelope.invocation_id == id)
            .cloned()
            .collect();
        let crashed_post: Vec<Event> = events[events_at_crash..]
            .iter()
            .filter(|e| e.envelope.invocation_id == id)
            .cloned()
            .collect();
        if let Err(violations) = oracle::check_invocation_trace_prefix(&crashed_pre) {
            panic!("crashed arc's pre-crash segment not a canonical prefix: {violations:?}");
        }
        if let Err(violations) = oracle::check_resume_trace(&crashed_post) {
            panic!("crashed arc's resumed segment not a canonical resume trace: {violations:?}");
        }
        for (sibling, _) in ordinals_by_invocation(&events)
            .iter()
            .filter(|(other, _)| **other != id)
        {
            let arc: Vec<Event> = events
                .iter()
                .filter(|e| e.envelope.invocation_id == *sibling)
                .cloned()
                .collect();
            oracle::assert_valid_trace(&arc);
        }
    }

    /// E2's sharpest case: one invocation blowing its budget never
    /// touches a concurrent sibling's spend.
    #[tokio::test]
    async fn concurrent_budgets_do_not_cross_contaminate() {
        let mut entries = std::collections::HashMap::new();
        entries.insert(
            "claude-sim".to_string(),
            crate::pricing::ModelPricing {
                // Each scripted turn reads 100 input tokens → $1.00.
                input_per_million: 10_000.0,
                output_per_million: 0.0,
                cache_read_per_million: None,
                cache_write_per_million: None,
                cache_write_1h_per_million: None,
            },
        );
        let pricing = Arc::new(PricingTable::from_map(entries));
        let world = SimWorld::with_pricing(19, 5.0, pricing).await;

        // Ordinal 0: six $1 turns — crosses the $5 budget mid-run.
        // Ordinal 1: one turn plus the end turn — comfortably under.
        let scripts = vec![script_for(0, 0, 6), script_for(1, 0, 1)];
        let outcomes = world.run_many(scripts).await;

        let ordinals = ordinals_by_invocation(&world.sink.events());
        for (id, ordinal) in &ordinals {
            let outcome = &outcomes[*ordinal];
            match ordinal {
                0 => assert!(
                    matches!(outcome, Ok(InvocationOutcome::BudgetExceeded { .. })),
                    "invocation {id} (big spender): expected BudgetExceeded, got {outcome:?}"
                ),
                _ => assert!(
                    matches!(outcome, Ok(InvocationOutcome::Completed { .. })),
                    "invocation {id} (frugal): its sibling's overspend must not \
                     trip this budget; got {outcome:?}"
                ),
            }
        }
    }
}

/// The seeded-random-interleaving sweep from the plan's Phase 2
/// verification design: many (seed, N, script-shape) combinations, each
/// run concurrently and held to the partitioned oracle plus
/// conservation. Per-invocation entropy is ordinal-derived, so a
/// failure's per-invocation signature reproduces even where the global
/// interleaving doesn't.
#[cfg(test)]
mod concurrency_properties {
    use proptest::prelude::*;

    use super::tests::{end_turn, sim_tool_call_with};
    use super::*;
    use crate::events::EventPayload;
    use crate::test_support::oracle;

    fn script_for(i: usize, len: usize) -> FixtureClient {
        let llm = FixtureClient::new();
        for k in 0..len {
            llm.push_response(sim_tool_call_with(
                &format!("i{i}c{k}"),
                json!({"step": format!("{i}-{k}")}),
            ));
        }
        llm.push_response(end_turn(&format!("done-{i}")));
        llm
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 16,
            ..ProptestConfig::default()
        })]

        #[test]
        fn concurrent_happy_sweep(
            seed in 1u64..=u64::MAX / 2,
            lens in proptest::collection::vec(1usize..=3, 2..=4),
        ) {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            rt.block_on(async {
                let world = SimWorld::new(seed, 500.0).await;
                let scripts = lens
                    .iter()
                    .enumerate()
                    .map(|(i, &len)| script_for(i, len))
                    .collect();
                let outcomes = world.run_many(scripts).await;
                for outcome in &outcomes {
                    prop_assert!(
                        matches!(outcome, Ok(InvocationOutcome::Completed { .. })),
                        "expected Completed, got {:?}",
                        outcome
                    );
                }

                let events = world.sink.events();
                if let Err(violations) =
                    oracle::check_concurrent_trace(&events, lens.len())
                {
                    let lines: Vec<String> =
                        violations.iter().map(|v| format!("  - {v}")).collect();
                    prop_assert!(false, "oracle violations:\n{}", lines.join("\n"));
                }

                // Conservation: per-invocation LLM turns match each
                // script exactly (len tool turns + 1 end turn).
                let mut seen = 0usize;
                for event in &events {
                    if let EventPayload::Triggered(t) = &event.payload {
                        let ordinal =
                            t.trigger_payload["sim"].as_u64().expect("ordinal") as usize;
                        let turns = super::crash_dst::completed_llm_turns(
                            &world,
                            &event.envelope.invocation_id.to_string(),
                        )
                        .await;
                        prop_assert_eq!(
                            turns,
                            lens[ordinal] + 1,
                            "invocation {} (ordinal {}) LLM-turn conservation",
                            event.envelope.invocation_id,
                            ordinal
                        );
                        seen += 1;
                    }
                }
                prop_assert_eq!(seen, lens.len(), "one Triggered root per script");
                Ok(())
            })?;
        }
    }
}
