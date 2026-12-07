//! Invocation summary consumer (#216).
//!
//! Keeps a one-line, operator-facing status per invocation, generated
//! by a cheap configured model: what work was expected (from the
//! trigger payload), what it is doing now (rolling, from each model
//! turn), and how it ended. The line lands on the dashboard's
//! invocation surfaces via the projection's `invocation_summary`
//! table.
//!
//! Design constraints (issue #216 — binding):
//!
//! - **Never in the execution path.** This is an async event consumer,
//!   the same family as the projection/heartbeat consumers. It reads
//!   lifecycle events off the bus and writes nothing but its own
//!   `invocation.summary` events; the runner, reducer, WAL, and agent
//!   conversation are untouched, so resume/drain equivalence cannot
//!   be affected.
//! - **Incremental, never the conversation.** A rolling update's input
//!   is the prior summary plus the *latest* response content — full
//!   re-reads were ruled out analytically (a median invocation carries
//!   2.24M input tokens; re-reading them per turn costs more than the
//!   invocation itself).
//! - **Operator-costed.** Every summary event carries the summariser's
//!   own usage/cost on `envelope.cost` under the reserved `summary`
//!   agent id, exactly as `llm_response` events do for real agents —
//!   `fq costs` and the dashboard's per-model split report it with no
//!   changes to the costs path, and no invocation budget is touched.
//! - **Best-effort.** A summariser LLM failure is logged and the
//!   triggering event acked: a missing summary line is cosmetic, and a
//!   retry storm against a broken cheap model would cost more than it
//!   is worth. Only a failed *publish* is NAK'd (the summary was
//!   already paid for; redelivery re-tries the emit).
//!
//! Delivery semantics: at-least-once from JetStream. A redelivered
//! lifecycle event re-generates one summary line — idempotent at the
//! projection (last write per invocation wins) at the price of a
//! duplicate penny-call, which the ack-early posture below makes rare.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::oneshot;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::agent::AgentId;
use crate::bus::{BusError, EventBus};
use crate::events::{
    CostMetadata, Event, EventPayload, InvocationSummaryPayload, Message, RequestParams,
    SummaryKind, subjects,
};
use crate::llm::{ChatRequest, LlmClient};
use crate::pricing::served::ServedPricing;

use super::durable_consumer::{
    DeliverFrom, DurableConsumerConfig, DurableConsumerError, HandlerError, run_durable_consumer,
};

/// Name of the durable JetStream consumer.
pub const CONSUMER_NAME: &str = "fq-summary";

/// The lifecycle moments the summariser reacts to. Derived from the producer
/// helpers so subject changes cannot leave the consumer filters behind.
fn filter_subjects(agent: &str) -> Vec<String> {
    vec![
        subjects::agent_triggered(agent),
        subjects::agent_llm_response(agent),
        subjects::agent_completed(agent),
        subjects::agent_failed(agent),
    ]
}

/// Cap on how much of a trigger payload reaches the summariser —
/// payloads are operator/task-sized in practice; this only guards
/// against a pathological blob.
const MAX_TRIGGER_CHARS: usize = 4_000;

/// Cap on how much of a model turn reaches the summariser. Median
/// assistant output is ~220 tokens; this only guards the tail.
const MAX_CONTENT_CHARS: usize = 4_000;

/// Invocation summary consumer. Owns the bus, the cheap model's
/// client, and the pricing table; spawn via [`Self::run`].
pub struct SummaryConsumer {
    bus: EventBus,
    llm: Arc<dyn LlmClient>,
    /// A handle on the table the daemon is serving, so the summariser's
    /// own spend is priced by whatever the last refresh accepted
    /// (<https://github.com/bricef/factor-q/issues/344>) rather than by
    /// the table this consumer was constructed with.
    pricing: ServedPricing,
    model: String,
    max_line_chars: usize,
    /// Current line per in-flight invocation — the "prior summary" a
    /// rolling update refines. In-memory only: after a daemon restart
    /// the next model turn simply starts a fresh line (a briefly
    /// stale line is acceptable; rebuilding from our own emitted
    /// events is not worth the machinery).
    summaries: Mutex<HashMap<Uuid, String>>,
    /// Test-only durable-name override; also switches the consumer to
    /// deliver-new-only (the coordination consumer's isolation
    /// pattern — each test gets a fresh cursor on the shared stream).
    test_consumer_name: Option<String>,
    /// Test-only agent scope: narrows the filter subjects to one
    /// agent id so parallel tests never summarise each other's events.
    test_agent_scope: Option<String>,
    /// The response budget [`Self::handle_event`]'s inline LLM call
    /// runs under — the worker's `llm_timeout_secs`. The durable's ack
    /// window is sized from it; see [`Self::ack_wait`].
    llm_deadline: Duration,
}

impl SummaryConsumer {
    pub fn new(
        bus: EventBus,
        llm: Arc<dyn LlmClient>,
        pricing: impl Into<ServedPricing>,
        model: String,
        max_line_chars: usize,
    ) -> Self {
        Self {
            bus,
            llm,
            pricing: pricing.into(),
            model,
            max_line_chars,
            summaries: Mutex::new(HashMap::new()),
            test_consumer_name: None,
            test_agent_scope: None,
            llm_deadline: crate::llm::LlmTimeouts::default().request,
        }
    }

    /// The response budget this consumer's model calls run under —
    /// `[worker] llm_timeout_secs`, which the daemon passes in because
    /// the summariser shares the worker's LLM client and therefore its
    /// deadlines. Without it the durable's ack window would be sized
    /// for a handler that only writes to SQLite.
    pub fn with_llm_deadline(mut self, deadline: Duration) -> Self {
        self.llm_deadline = deadline;
        self
    }

    /// The ack window this consumer's durable needs.
    ///
    /// **Not the bus default.** `handle_event` calls the model inline,
    /// so a summary may legitimately be in flight for the whole
    /// response budget. At the bus-wide `ack_wait` — sized for a SQLite
    /// write — a slow summary is redelivered *behind the one still
    /// generating it*, and the sequential loop then regenerates it and
    /// pays for it twice (#611 review). The budget plus the bus window
    /// is the honest bound: the model call, plus the ordinary
    /// allowance for everything around it.
    fn ack_wait(&self) -> Duration {
        self.llm_deadline + self.bus.redelivery_policy().ack_wait
    }

    /// Test-only isolation: a unique durable name (deliver-new-only)
    /// scoped to a single agent's events. Mirrors
    /// `CoordinationConsumer::with_test_consumer_name`.
    pub fn with_test_scope(mut self, consumer_name: String, agent_id: String) -> Self {
        self.test_consumer_name = Some(consumer_name);
        self.test_agent_scope = Some(agent_id);
        self
    }

    /// Run the consumer loop until `shutdown` fires.
    pub async fn run(self, shutdown: oneshot::Receiver<()>) -> Result<(), SummaryConsumerError> {
        info!(model = %self.model, "invocation summary consumer starting");
        let filter_agent = self.test_agent_scope.as_deref().unwrap_or("*");
        let filter_subjects = filter_subjects(filter_agent);
        // A test-name override pairs with deliver-from-new so each
        // test gets a fresh cursor on the shared stream (see
        // [`Self::with_test_scope`]).
        let (durable_name, deliver_from) = match &self.test_consumer_name {
            Some(name) => (name.clone(), DeliverFrom::New),
            None => (CONSUMER_NAME.to_string(), DeliverFrom::Beginning),
        };
        let config = DurableConsumerConfig {
            durable_name,
            filter_subjects,
            deliver_from,
            strict_order: false,
            ack_wait: Some(self.ack_wait()),
        };
        run_durable_consumer(&self.bus, config, shutdown, |delivery| {
            self.handle_event(delivery.event)
        })
        .await
        .map_err(SummaryConsumerError::from)
    }

    /// Summarise one lifecycle event. The shared loop owns the
    /// ack: every skipped/best-effort path returns `Ok` (acked),
    /// and only a failed publish is a transient error (NAK'd).
    async fn handle_event(&self, event: Event) -> Result<(), HandlerError> {
        // Never react to our own (or any sentinel-agent) events —
        // belt-and-braces against a summarisation loop; the filters
        // are already narrower than this.
        if event.envelope.agent_id.as_str() == AgentId::SUMMARY_STR
            || event.envelope.agent_id.as_str() == AgentId::SYSTEM_STR
        {
            return Ok(());
        }

        let invocation_id = event.envelope.invocation_id;
        let agent_id = event.envelope.agent_id.as_str();
        let (kind, instruction) = match &event.payload {
            EventPayload::Triggered(p) => {
                let task = truncate_chars(&p.trigger_payload.to_string(), MAX_TRIGGER_CHARS);
                (
                    SummaryKind::Start,
                    format!(
                        "Agent `{agent_id}` was just triggered with this payload:\n{task}\n\
                         Summarise what work is expected."
                    ),
                )
            }
            EventPayload::LlmResponse(p) => {
                let mut latest = String::new();
                if let Some(content) = p.text() {
                    latest.push_str(&truncate_chars(&content, MAX_CONTENT_CHARS));
                }
                let names: Vec<&str> = p.tool_calls().map(|t| t.tool_name.as_str()).collect();
                if !names.is_empty() {
                    latest.push_str(&format!("\n[calling tools: {}]", names.join(", ")));
                }
                if latest.trim().is_empty() {
                    // Nothing new to fold in.
                    return Ok(());
                }
                let prior = self
                    .summaries
                    .lock()
                    .expect("summaries lock")
                    .get(&invocation_id)
                    .cloned()
                    .unwrap_or_else(|| "(no prior summary)".to_string());
                (
                    SummaryKind::Progress,
                    format!(
                        "Prior status line: {prior}\n\
                         The agent's latest turn:\n{latest}\n\
                         Update the status line to reflect where the work is now."
                    ),
                )
            }
            EventPayload::Completed(p) => {
                let prior = self.take_summary(&invocation_id);
                // The agent's own declaration (#125): a completed run
                // may still have failed its task — the outcome line
                // must say so.
                let declared = match p.task_status {
                    crate::events::TaskStatus::Success => "SUCCESS".to_string(),
                    other => format!("{other:?}").to_uppercase(),
                };
                (
                    SummaryKind::Outcome,
                    format!(
                        "Prior status line: {prior}\n\
                         The invocation just COMPLETED; the agent declared its task \
                         outcome as {declared}. Write the final one-line outcome \
                         (what was delivered, or what the agent said went wrong)."
                    ),
                )
            }
            EventPayload::Failed(p) => {
                let prior = self.take_summary(&invocation_id);
                (
                    SummaryKind::Outcome,
                    format!(
                        "Prior status line: {prior}\n\
                         The invocation just FAILED ({:?}): {}. Write the final one-line \
                         outcome naming the real failure reason.",
                        p.error_kind, p.error_message
                    ),
                )
            }
            other => {
                debug!(event_type = ?std::mem::discriminant(other), "unexpected event on summary filter; ignoring");
                return Ok(());
            }
        };

        // The summariser call itself. A failure is logged and the
        // event acked — a missing line is cosmetic (see module doc).
        let request = ChatRequest {
            model: self.model.clone(),
            messages: vec![
                Message::System {
                    text: format!(
                        "You maintain a one-line status summary of an autonomous agent's \
                         work for a human operator's dashboard. Reply with EXACTLY one \
                         line, at most {} characters: present tense, status first, no \
                         preamble, no quotes. Example: `Fixing #83: tests green, opening \
                         the PR`.",
                        self.max_line_chars
                    ),
                },
                Message::User { text: instruction },
            ],
            tools: vec![],
            params: RequestParams {
                // Minimal, explicitly: gpt-5-family models otherwise
                // scale reasoning to fill max_tokens and return EMPTY
                // content — every summary silently skipped (found live
                // on gpt-5-nano; reasoning consumed all of 100 and,
                // raised to 400, all of 400).
                effort: Some(crate::events::Effort::Minimal),
                temperature: None,
                max_tokens: Some(150),
            },
        };
        let response = match self.llm.chat(request).await {
            Ok(r) => r,
            Err(err) => {
                warn!(
                    invocation_id = %invocation_id,
                    error = %err,
                    "summariser LLM call failed; skipping this summary"
                );
                return Ok(());
            }
        };

        let line = one_line(
            response.text().as_deref().unwrap_or(""),
            self.max_line_chars,
        );
        if line.is_empty() {
            // stop_reason in the warning is the diagnosis: MaxTokens
            // with empty content means reasoning ate the budget.
            warn!(
                invocation_id = %invocation_id,
                stop_reason = ?response.stop_reason,
                output_tokens = response.usage.output_tokens,
                "summariser returned no content; skipping"
            );
            return Ok(());
        }

        // Cost the call against the pricing table (mirrors the runner:
        // an unpriced model reports $0 with a warning rather than
        // failing — but note the startup guarantee normally prevents
        // an unpriced summariser from running at all).
        // One snapshot, so the summariser's row cites the table that
        // priced it even across a refresh (review D-1).
        let table = self.pricing.current();
        let pricing = table.lookup(&self.model).copied();
        if pricing.is_none() {
            warn!(model = %self.model, "no pricing known for summary model; cost will be reported as $0");
        }
        let (input_cost, output_cost, total_cost) = pricing
            .map(|p| p.calculate(&response.usage))
            .unwrap_or((0.0, 0.0, 0.0));

        let summary_event = Event::new(
            AgentId::summary(),
            invocation_id,
            EventPayload::InvocationSummary(InvocationSummaryPayload {
                kind,
                summary: line.clone(),
            }),
        )
        .with_cost(CostMetadata {
            call_id: Uuid::now_v7(),
            model: self.model.clone(),
            input_tokens: response.usage.input_tokens,
            output_tokens: response.usage.output_tokens,
            cache_read_tokens: response.usage.cache_read_tokens,
            cache_write_tokens: response.usage.cache_write_tokens,
            input_cost,
            output_cost,
            total_cost,
            // The summariser has no invocation/agent budget of its
            // own; cumulative tracking is the cost view's job
            // (SUM over the `summary` agent's rows).
            cumulative_invocation_cost: total_cost,
            cumulative_agent_cost: total_cost,
            origin: Default::default(),
            // The summariser's spend is traceable to its prices like
            // everyone else's (#735).
            pricing_table: table.version(),
            reasoning_tokens: response.usage.reasoning_tokens,
            reported_cost: response.reported_cost_usd,
        });

        match self.bus.publish(&summary_event).await {
            Ok(_seq) => {
                if kind != SummaryKind::Outcome {
                    self.summaries
                        .lock()
                        .expect("summaries lock")
                        .insert(invocation_id, line);
                }
                debug!(invocation_id = %invocation_id, ?kind, "published invocation summary");
                Ok(())
            }
            // The summary was already paid for; a NAK'd
            // redelivery only re-tries the publish.
            Err(err) => Err(HandlerError::transient(err)),
        }
    }

    /// Remove and return the invocation's current line (terminal
    /// events bound the map's size).
    fn take_summary(&self, invocation_id: &Uuid) -> String {
        self.summaries
            .lock()
            .expect("summaries lock")
            .remove(invocation_id)
            .unwrap_or_else(|| "(no prior summary)".to_string())
    }
}

/// First line of `text`, truncated to `max_chars` characters.
fn one_line(text: &str, max_chars: usize) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    truncate_chars(line, max_chars)
}

/// Truncate to at most `max_chars` characters (not bytes — the line
/// may carry multi-byte punctuation from the model).
fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Errors from the summary consumer's run loop.
#[derive(Debug, thiserror::Error)]
pub enum SummaryConsumerError {
    #[error("bus error: {0}")]
    Bus(#[from] BusError),

    #[error("summary consumer stream error: {0}")]
    Stream(String),
}

impl From<DurableConsumerError> for SummaryConsumerError {
    fn from(err: DurableConsumerError) -> Self {
        match err {
            DurableConsumerError::Bus(err) => Self::Bus(err),
            DurableConsumerError::Stream(err) => Self::Stream(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{
        ConfigSnapshot, FailedPayload, FailureKind, FailurePhase, InvocationTotals,
        LlmResponsePayload, SandboxSnapshot, StopReason, TokenUsage, TriggerSource,
        TriggeredPayload,
    };
    use crate::llm::ChatResponse;
    use crate::llm::fixture::FixtureClient;
    use crate::pricing::{ModelPricing, PricingTable};
    use futures::StreamExt;
    use std::collections::HashMap as StdHashMap;
    use std::time::Duration;

    fn nats_subject_matches(filter: &str, subject: &str) -> bool {
        let mut filter_tokens = filter.split('.');
        let mut subject_tokens = subject.split('.');

        loop {
            match (filter_tokens.next(), subject_tokens.next()) {
                (Some("*"), Some(_)) => {}
                (Some(filter), Some(subject)) if filter == subject => {}
                (None, None) => return true,
                _ => return false,
            }
        }
    }

    #[test]
    fn production_filters_match_representative_event_subjects() {
        let production_filters = filter_subjects("*");
        let representative_subjects = [
            subjects::agent_triggered("representative-agent"),
            subjects::agent_llm_response("representative-agent"),
            subjects::agent_completed("representative-agent"),
            subjects::agent_failed("representative-agent"),
        ];

        for (filter, subject) in production_filters.iter().zip(representative_subjects) {
            assert!(
                nats_subject_matches(filter, &subject),
                "production filter {filter} does not match event subject {subject}"
            );
        }
    }

    fn canned(line: &str) -> ChatResponse {
        ChatResponse {
            parts: vec![crate::events::AssistantPart::Text {
                text: line.to_string(),
            }],
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage {
                input_tokens: 400,
                output_tokens: 20,
                ..Default::default()
            },
            reported_cost_usd: None,
        }
    }

    fn priced_table() -> Arc<PricingTable> {
        let mut entries = StdHashMap::new();
        entries.insert(
            "cheap-model".to_string(),
            ModelPricing {
                input_per_million: 1.0,
                output_per_million: 5.0,
                cache_read_per_million: None,
                cache_write_per_million: None,
                cache_write_1h_per_million: None,
            },
        );
        Arc::new(PricingTable::from_map(entries))
    }

    /// A per-test world over the shared dev broker: unique agent id,
    /// unique durable consumer, deliver-new-only — so parallel tests
    /// neither steal each other's lifecycle events nor cross-read
    /// each other's summaries (assertions filter by invocation id).
    struct World {
        bus: EventBus,
        agent: AgentId,
        fixture: FixtureClient,
        shutdown: Option<oneshot::Sender<()>>,
        handle: tokio::task::JoinHandle<Result<(), SummaryConsumerError>>,
    }

    impl World {
        async fn start(url: &str) -> Self {
            let bus = EventBus::connect(url).await.expect("connect NATS");
            let tag = Uuid::now_v7().simple().to_string();
            let agent = AgentId::new(format!("sumtest-{tag}")).unwrap();
            let fixture = FixtureClient::new();
            let consumer = SummaryConsumer::new(
                bus.clone(),
                Arc::new(fixture.clone()),
                priced_table(),
                "cheap-model".to_string(),
                120,
            )
            .with_test_scope(format!("fq-sum-test-{tag}"), agent.as_str().to_string());
            let (tx, rx) = oneshot::channel();
            let handle = tokio::spawn(consumer.run(rx));
            tokio::time::sleep(Duration::from_millis(300)).await;
            Self {
                bus,
                agent,
                fixture,
                shutdown: Some(tx),
                handle,
            }
        }

        fn triggered(&self, inv: Uuid) -> Event {
            Event::new(
                self.agent.clone(),
                inv,
                EventPayload::Triggered(TriggeredPayload {
                    trigger_id: None,
                    trigger_source: TriggerSource::Manual,
                    trigger_subject: None,
                    trigger_payload: serde_json::json!({
                        "task": "Fix issue #7: the widget frobs backwards"
                    }),
                    config_snapshot: serde_json::from_value::<ConfigSnapshot>(serde_json::json!({
                        "name": self.agent.as_str(),
                        "model": "big-model",
                        "system_prompt": "",
                        "tools": [],
                        "sandbox": SandboxSnapshot::default(),
                        "budget": null,
                    }))
                    .expect("valid snapshot"),
                }),
            )
        }

        async fn stop(mut self) {
            if let Some(tx) = self.shutdown.take() {
                let _ = tx.send(());
            }
            let _ = self.handle.await;
        }
    }

    /// Await the next summary event for `inv`, skipping other tests'
    /// summaries on the shared `fq.agent.summary.*` subject.
    async fn await_summary(
        sub: &mut (impl futures::Stream<Item = Result<Event, BusError>> + Unpin),
        inv: Uuid,
    ) -> (SummaryKind, String, Event) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let remaining = deadline
                .checked_duration_since(tokio::time::Instant::now())
                .expect("summary for the invocation within deadline");
            let event = tokio::time::timeout(remaining, sub.next())
                .await
                .expect("summary event within deadline")
                .expect("subscription open")
                .expect("decoded event");
            if event.envelope.invocation_id != inv {
                continue;
            }
            let EventPayload::InvocationSummary(p) = &event.payload else {
                panic!("expected InvocationSummary, got {:?}", event.payload);
            };
            return (p.kind, p.summary.clone(), event.clone());
        }
    }

    /// One-line/truncation helpers are pure — pin their edges.
    #[test]
    fn one_line_takes_first_line_and_truncates_by_chars() {
        assert_eq!(one_line("status here\nsecond line", 120), "status here");
        assert_eq!(one_line("", 120), "");
        let long = "x".repeat(200);
        let cut = one_line(&long, 20);
        assert_eq!(cut.chars().count(), 20);
        assert!(cut.ends_with('…'));
        // Multi-byte safety: no panic, counts characters not bytes.
        assert_eq!(
            truncate_chars("é".repeat(10).as_str(), 5).chars().count(),
            5
        );
    }

    /// End-to-end over a real broker: a triggered event produces a
    /// start summary event under the reserved `summary` agent, with
    /// the summariser's own cost on the envelope (the
    /// operator-overhead accounting #216 requires).
    #[tokio::test]
    async fn triggered_event_produces_costed_start_summary() {
        let server = crate::test_support::nats::test_nats();
        let url = server.url().to_string();
        let world = World::start(&url).await;
        world
            .fixture
            .push_response(canned("Fixing #7: work not yet started"));

        let mut sub = world
            .bus
            .subscribe(subjects::agent_invocation_summary(AgentId::SUMMARY_STR))
            .await
            .expect("subscribe");

        let inv = Uuid::now_v7();
        world
            .bus
            .publish(&world.triggered(inv))
            .await
            .expect("publish");

        let (kind, line, event) = await_summary(&mut sub, inv).await;
        assert_eq!(event.envelope.agent_id.as_str(), AgentId::SUMMARY_STR);
        assert_eq!(kind, SummaryKind::Start);
        assert_eq!(line, "Fixing #7: work not yet started");
        // The cost is baked into the envelope: 400 in @ $1/M + 20 out
        // @ $5/M.
        let cost = event.envelope.cost.as_ref().expect("cost metadata");
        assert_eq!(cost.model, "cheap-model");
        assert!((cost.total_cost - (400.0 * 1e-6 + 20.0 * 5e-6)).abs() < 1e-12);

        world.stop().await;
    }

    /// A summariser LLM failure is logged and skipped — the consumer
    /// stays alive and the next event still summarises.
    #[tokio::test]
    async fn llm_failure_is_skipped_and_consumer_survives() {
        let server = crate::test_support::nats::test_nats();
        let url = server.url().to_string();
        let world = World::start(&url).await;
        world
            .fixture
            .push_error(crate::llm::LlmError::RequestFailed(
                "summariser down".to_string(),
            ));
        world
            .fixture
            .push_response(canned("Recovered: summarising again"));

        let mut sub = world
            .bus
            .subscribe(subjects::agent_invocation_summary(AgentId::SUMMARY_STR))
            .await
            .expect("subscribe");

        // First event: LLM errors — no summary. Second: succeeds.
        let inv1 = Uuid::now_v7();
        let inv2 = Uuid::now_v7();
        world
            .bus
            .publish(&world.triggered(inv1))
            .await
            .expect("publish 1");
        world
            .bus
            .publish(&world.triggered(inv2))
            .await
            .expect("publish 2");

        let (_, line, _) = await_summary(&mut sub, inv2).await;
        assert_eq!(line, "Recovered: summarising again");

        world.stop().await;
    }

    /// A rolling update folds the prior line and the latest turn into
    /// the summariser's input — never the conversation.
    #[tokio::test]
    async fn rolling_update_feeds_prior_summary_plus_latest_turn_only() {
        let server = crate::test_support::nats::test_nats();
        let url = server.url().to_string();
        let world = World::start(&url).await;
        world
            .fixture
            .push_response(canned("Fixing #7: reading the issue"));
        world
            .fixture
            .push_response(canned("Fixing #7: editing widget.rs"));

        let mut sub = world
            .bus
            .subscribe(subjects::agent_invocation_summary(AgentId::SUMMARY_STR))
            .await
            .expect("subscribe");

        let inv = Uuid::now_v7();
        world
            .bus
            .publish(&world.triggered(inv))
            .await
            .expect("publish");
        let _ = await_summary(&mut sub, inv).await;

        world
            .bus
            .publish(&Event::new(
                world.agent.clone(),
                inv,
                EventPayload::LlmResponse(LlmResponsePayload {
                    round: 0,
                    call_id: Uuid::now_v7(),
                    parts: vec![crate::events::AssistantPart::Text {
                        text: "I'll edit widget.rs to reverse the frob.".to_string(),
                    }],
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                    origin: Default::default(),
                    parts_withheld: None,
                }),
            ))
            .await
            .expect("publish llm_response");

        let (kind, _, _) = await_summary(&mut sub, inv).await;
        assert_eq!(kind, SummaryKind::Progress);

        // The summariser's second request must contain the prior line
        // and the latest content — and must NOT be conversation-sized.
        let requests = world.fixture.requests();
        let second = &requests[1];
        // Reasoning must be pinned to Minimal: gpt-5-family models
        // otherwise burn the whole max_tokens budget thinking and
        // return no content at all.
        assert_eq!(second.params.effort, Some(crate::events::Effort::Minimal));
        let user_text = second.messages[1].text().unwrap();
        let user = user_text.as_str();
        assert!(
            user.contains("Fixing #7: reading the issue"),
            "prior line fed in: {user}"
        );
        assert!(
            user.contains("reverse the frob"),
            "latest turn fed in: {user}"
        );

        world.stop().await;
    }

    /// A failed invocation gets an Outcome summary.
    #[tokio::test]
    async fn failed_event_produces_outcome_summary() {
        let server = crate::test_support::nats::test_nats();
        let url = server.url().to_string();
        let world = World::start(&url).await;
        world
            .fixture
            .push_response(canned("Failed: budget exceeded before the PR"));

        let mut sub = world
            .bus
            .subscribe(subjects::agent_invocation_summary(AgentId::SUMMARY_STR))
            .await
            .expect("subscribe");

        let inv = Uuid::now_v7();
        world
            .bus
            .publish(&Event::new(
                world.agent.clone(),
                inv,
                EventPayload::Failed(FailedPayload {
                    error_kind: FailureKind::BudgetExceeded,
                    error_message: "over budget".to_string(),
                    phase: FailurePhase::LlmResponse,
                    partial_totals: InvocationTotals::default(),
                    detail: None,
                }),
            ))
            .await
            .expect("publish failed event");

        let (kind, _, _) = await_summary(&mut sub, inv).await;
        assert_eq!(kind, SummaryKind::Outcome);

        world.stop().await;
    }
}
