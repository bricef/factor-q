//! A successful model call's `llm.response`, owed to the stream until its
//! publish returns (issue 1168), and a failed sampling or elicitation
//! call's `llm.failure`, owed the same way (issue 1167).
//!
//! The event is the only one carrying what the call cost. The call's row
//! is closed with its cost before the event goes out, SQL first, as every
//! WAL write, so a bus fault or a stop at the publish used to leave the run
//! in flight with the cost on no event, and the resume replayed the row and
//! went on without it: no cost report counted the call. Now the close
//! keeps the event on the row, and the row lets it go once the publish
//! returns (`store/llm_response.rs` and `store/llm_failure.rs` have why,
//! and why that counts once); a resume publishes whatever a row still
//! keeps, the very event, before the run goes on.
//!
//! A failed agent turn's `llm.failure` is not one of these: the turn ends
//! its run, and a resume reproduces that ending, its `llm.failure` first
//! (`deferral.rs`). A sampling or elicitation call's failure does not end
//! the run, which goes on as after a response.
//!
//! **Only the last call can owe one.** Every publish here is awaited
//! before the run does anything else, and an error from it ends the run's
//! drive, so no later call starts while one is owed. A drain or a halt
//! stops the run at a step boundary, after the row let the event go. What
//! a resume finds is the run's last call, stopped at or just after its
//! publish, and every call before it is left alone. A sampling or
//! elicitation call runs while the tool that asked for it runs, so a stop
//! at its publish leaves that tool call ambiguous too: the resume that
//! publishes what it owes is the operator's, once `fq invocation resume`
//! has recorded the tool's interrupted result.
//!
//! A child of `runner.rs`, as `deferral.rs` is, so the runner's config,
//! store and publish chain stay private.

use tracing::{error, warn};
use uuid::Uuid;

use super::publish_failure::Refused;
use super::{ReducerRunner, map_store_err};
use crate::agent::AgentId;
use crate::events::{Event, EventParseError, EventPayload};
use crate::worker::ExecutorError;
use crate::worker::reducer::rounds::totals_of_wal_rows;
use crate::worker::reducer::types::Reducer;
use crate::worker::store::{LlmDispatchRow, ToolDispatchRow};

impl<R: Reducer + Send + Sync> ReducerRunner<R> {
    /// Close a successful call's row on its `response` (the response JSON)
    /// and `cost_usd`, keeping `event`, its `llm.response`, in the same
    /// write; publish the event; then let the row's copy go. A fault at the
    /// publish, or a stop before the last write, leaves the copy for the
    /// resume to publish. An event the broker refuses for its size goes out
    /// less its parts, and the row keeps the whole one (`withheld.rs`).
    pub(super) async fn close_and_publish_response(
        &self,
        cursor: &mut Option<Uuid>,
        invocation_id: &str,
        request_id: &str,
        response: &str,
        cost_usd: f64,
        mut event: Event,
    ) -> Result<(), ExecutorError> {
        // Chained here as `publish_chained` will chain it, so the event the
        // row keeps is the one published.
        event.envelope.parent_event_id = *cursor;
        let completed_at = self.config.clock.unix_now_ms();
        self.config
            .store
            .write_llm_responded(
                invocation_id,
                request_id,
                response,
                cost_usd,
                completed_at,
                &event,
            )
            .await
            .map_err(map_store_err)?;
        self.publish_response(cursor, event).await?;
        self.config
            .store
            .mark_llm_response_published(invocation_id, request_id)
            .await
            .map_err(map_store_err)
    }

    /// Publish every event the run's rows still keep for the stream, the
    /// very events: each `llm.response`, then each sampling or elicitation
    /// call's `llm.failure`, each in the order the rows closed, letting
    /// each go once it is out. Returns the event chain's cursor: the last
    /// one published, which the resumed run's own events chain on from, as
    /// a reproduced failure's `failed` chains on from its `llm.failure`;
    /// `None` when nothing was owed, and the resumed chain starts fresh.
    ///
    /// Each is measured first, unless it went out without its parts live,
    /// when the refusal it records decides. One refused for its size goes
    /// out less its parts, with the call's cost, and the run ends on the
    /// refusal's `failed`, with the totals its rows record (`llms`,
    /// `tools`), as the live run ended (#828, issue 1017), rather than go on
    /// or be left in flight for every start to refuse again
    /// (`withheld.rs`).
    pub(super) async fn publish_owed(
        &self,
        agent_id: &AgentId,
        invocation_id: Uuid,
        llms: &[LlmDispatchRow],
        tools: &[ToolDispatchRow],
    ) -> Result<Option<Uuid>, ExecutorError> {
        let inv_str = invocation_id.to_string();
        let store = &self.config.store;
        let responses = store
            .unpublished_llm_responses(&inv_str)
            .await
            .map_err(map_store_err)?;
        let failures = store
            .unpublished_llm_failures(&inv_str)
            .await
            .map_err(map_store_err)?;
        let responses = responses
            .into_iter()
            .map(|(id, kept)| (Kept::Response, id, kept));
        let failures = failures
            .into_iter()
            .map(|(id, kept)| (Kept::Failure, id, kept));
        let owed = responses.chain(failures);
        let mut cursor = None;
        for (kind, request_id, stored) in owed {
            let event = match owed_event(kind, invocation_id, &request_id, &stored, llms) {
                Owed::Publish(event) => *event,
                Owed::Unreadable { error, cost_usd } => {
                    let kept = kind.event_type();
                    error!(
                        invocation_id = %invocation_id,
                        call_id = %request_id,
                        cost_usd = ?cost_usd,
                        error = %error,
                        "the call's row keeps an {kept} this build cannot read, so it is not \
                         published: the call's cost reaches no {kept} and no cost report, only \
                         the run's totals; the copy stays on the row"
                    );
                    continue;
                }
                Owed::NotTheCalls => {
                    warn!(
                        invocation_id = %invocation_id,
                        call_id = %request_id,
                        "the call's row keeps an event that is not its {}; nothing is \
                         published, and the call's cost reaches only the run's totals",
                        kind.event_type()
                    );
                    continue;
                }
            };
            // A copy that went out without its parts records the refusal the
            // live run met, which decides whatever the broker's limit is now.
            let refused = Refused::recorded_on(&event)
                .or_else(|| Refused::measure(&*self.config.sink, &event, stored.len()));
            if let Some(refused) = refused {
                cursor = self
                    .publish_without_parts(&event, &refused)
                    .await?
                    .or(cursor);
                let totals = totals_of_wal_rows(llms, tools);
                let failed = refused.failed_event(agent_id, invocation_id, totals);
                self.fail_mid_step(&mut cursor, agent_id, failed).await?;
                return Err(refused.failure());
            }
            // Its own parent, as it went out the first time, whatever the
            // cursor holds.
            let mut published = None;
            self.publish_chained(&mut published, event).await?;
            cursor = published;
            let let_go = match kind {
                Kept::Response => {
                    store
                        .mark_llm_response_published(&inv_str, &request_id)
                        .await
                }
                Kept::Failure => {
                    store
                        .mark_llm_failure_published(&inv_str, &request_id)
                        .await
                }
            };
            let_go.map_err(map_store_err)?;
        }
        Ok(cursor)
    }
}

/// Which event a row keeps for the stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kept {
    /// A successful call's `llm.response`.
    Response,
    /// A failed sampling or elicitation call's `llm.failure`.
    Failure,
}

impl Kept {
    /// The kept event's type, as the log reads it.
    fn event_type(self) -> &'static str {
        match self {
            Self::Response => "llm.response",
            Self::Failure => "llm.failure",
        }
    }

    /// Whether `payload` is this kind of event, of call `request_id`.
    fn is_the_calls(self, payload: &EventPayload, request_id: &str) -> bool {
        match (self, payload) {
            (Self::Response, EventPayload::LlmResponse(response)) => {
                response.call_id.to_string() == request_id
            }
            (Self::Failure, EventPayload::LlmFailure(failure)) => {
                failure.call_id.to_string() == request_id
            }
            _ => false,
        }
    }
}

/// What a resume makes of one copy a row keeps. Decided apart from the
/// publish and the log, so a test can read the decision.
#[derive(Debug)]
enum Owed {
    /// The call's own kept event, naming this run and this call: it is
    /// published.
    Publish(Box<Event>),
    /// A copy this build cannot read as every consumer of the log reads an
    /// event: an envelope `schema_version` it does not read, or a shape it
    /// does not know, as after a deploy across an event-schema change, the
    /// very restart that resumes the run. That is the call's history, not
    /// garbage, and its cost then reaches no event, so the loss is logged at
    /// error with `cost_usd`, the cost the call's row records. The copy
    /// stays on the row, and the run goes on.
    Unreadable {
        error: EventParseError,
        cost_usd: Option<f64>,
    },
    /// A readable event that is not this run's and this call's kept event of
    /// its kind: only a hand edit makes one. Logged at warn.
    NotTheCalls,
}

/// Read `stored`, the copy of `kind` the row of call `request_id` keeps, as
/// every consumer of the log reads an event, and decide what becomes of it.
/// `llms` are the run's rows, for the cost an unreadable copy carries.
fn owed_event(
    kind: Kept,
    invocation_id: Uuid,
    request_id: &str,
    stored: &str,
    llms: &[LlmDispatchRow],
) -> Owed {
    let event = match Event::from_wire(stored.as_bytes()) {
        Ok(event) => event,
        Err(error) => {
            let cost_usd = llms
                .iter()
                .find(|row| row.request_id == request_id)
                .and_then(|row| row.cost_usd);
            return Owed::Unreadable { error, cost_usd };
        }
    };
    let the_calls = event.envelope.invocation_id == invocation_id
        && kind.is_the_calls(&event.payload, request_id);
    if the_calls {
        Owed::Publish(Box::new(event))
    } else {
        Owed::NotTheCalls
    }
}

// A response too large for the broker goes out less its parts (issue 1017).
mod withheld;

#[cfg(test)]
mod tests;
