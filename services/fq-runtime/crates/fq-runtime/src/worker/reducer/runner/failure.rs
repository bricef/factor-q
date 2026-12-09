//! Closing an LLM call that produced no response (#447).
//!
//! Split from `runner.rs` to keep that file inside its size budget —
//! a child module, so the runner's private config and round ledger
//! stay private while this code can still reach them.

use tracing::warn;
use uuid::Uuid;

use super::{ReducerRunner, map_store_err};
use crate::events::{self as events, Event, EventPayload, InvocationTotals, LlmCallOrigin};
use crate::worker::ExecutorError;
use crate::worker::reducer::emit::{self, FailedCall};
use crate::worker::reducer::types::Reducer;

impl<R: Reducer + Send + Sync> ReducerRunner<R> {
    /// Close a call that produced no response: WAL `dispatched` →
    /// `completed(is_error)`, then the two events that make the failure
    /// visible — `llm.dispatched`, so the middle state the WAL already
    /// records is on the bus too, and the terminal `llm.failure`.
    ///
    /// Before this existed both arms closed the WAL and returned
    /// without touching the bus, so the trail held an `llm.request`
    /// with no outcome and a consumer folding the pair could not tell
    /// "the call failed" from "the event was lost" (#447).
    ///
    /// Both events are made before the WAL writes, chained as they will
    /// go out, and the write that closes the row keeps the `llm.failure` on
    /// it (`store/llm_failure.rs`): it is the only event carrying the call's
    /// usage and cost, and a resume that finds the run in flight publishes
    /// that very event again, so a stop before it went out loses neither
    /// figure, and one after it does not count them twice (issue 1108).
    ///
    /// The failure is stamped with a Round exactly as a response is
    /// ([`RoundLedger::for_call`](crate::worker::reducer::rounds::RoundLedger::for_call)):
    /// a failed agent turn consumes one, because a Round is a model turn
    /// that happened, not one that succeeded; a failed sampling or
    /// elicitation call belongs to the Round of the tool call it ran in.
    ///
    /// Invocation status is untouched. A failed *call* is not a failed
    /// *invocation* — an agent turn publishes `failed` separately, and
    /// a sampling failure is deliberately non-fatal.
    ///
    /// So a sampling or elicitation call's row lets its `llm.failure` go
    /// once the publish returns, as a successful call's row does: the run
    /// goes on, and a later resume must not publish it again. A stop
    /// before that leaves the copy for the resume (issue 1167). An agent
    /// turn's row keeps it, for the reproduction of the run's ending.
    ///
    /// An `llm.failure` the broker refuses for its size, a provider's long
    /// error text say, goes out without its error message, carrying the
    /// call's usage and cost, the row keeping that in the whole event's
    /// place, and the refusal is returned, which ends the run as before
    /// (#828; issue 1202, `owed_response/withheld.rs`).
    pub(super) async fn fail_llm_call(
        &self,
        call: FailedCall<'_>,
        totals: &mut InvocationTotals,
        cursor: &mut Option<Uuid>,
    ) -> Result<(), ExecutorError> {
        // Priced only when the provider's usage survived *and* the
        // model has pricing. Anything else leaves cost absent rather
        // than zero — `None` means "we cannot see what it billed".
        // One snapshot: the figure and the citation on the failure's
        // cost row are the same table's (review D-1).
        let table = self.config.pricing.current();
        let priced = call
            .usage
            .zip(table.lookup(call.model).copied())
            .map(|(usage, pricing)| pricing.calculate(&usage));
        let total_cost = priced.map(|(_, _, total)| total).unwrap_or(0.0);
        if call.usage.is_some() && priced.is_none() {
            warn!(
                model = %call.model,
                "no pricing known for model; recovered failure usage cannot be priced"
            );
        }
        // Recovered spend counts against the invocation and its budget
        // like any other: money the provider took is money spent.
        totals.total_cost += total_cost;

        // Chained here as `publish_chained` will chain them, so the
        // `llm.failure` the row keeps is the one published.
        let mut dispatched = Event::new(
            call.agent_id.clone(),
            call.invocation_id,
            EventPayload::LlmDispatched(events::LlmDispatchedPayload {
                call_id: call.call_id,
                model: call.model.to_string(),
            }),
        );
        dispatched.envelope.parent_event_id = *cursor;
        let mut failure = emit::llm_failure_event(
            self.rounds.for_call(call.invocation_id, call.origin),
            &call,
            priced,
            totals.total_cost,
            table.version(),
        );
        failure.envelope.parent_event_id = Some(dispatched.envelope.event_id);

        let inv_str = call.invocation_id.to_string();
        let req_str = call.call_id.to_string();
        self.config
            .store
            .write_llm_dispatched(&inv_str, &req_str, self.config.clock.unix_now_ms())
            .await
            .map_err(map_store_err)?;
        self.config
            .store
            .write_llm_failed(
                &inv_str,
                &req_str,
                &call.error_message,
                total_cost,
                self.config.clock.unix_now_ms(),
                &failure,
            )
            .await
            .map_err(map_store_err)?;

        self.publish_chained(cursor, dispatched).await?;
        self.publish_outcome(cursor, failure).await?;
        if *call.origin == LlmCallOrigin::AgentTurn {
            return Ok(());
        }
        self.config
            .store
            .mark_llm_failure_published(&inv_str, &req_str)
            .await
            .map_err(map_store_err)
    }
}
