//! A model call's outcome too large for the broker goes out without what
//! made it so, carrying the call's cost: an `llm.response` without its parts
//! (issue 1017), an `llm.failure` without its error message (issue 1202).
//!
//! The broker refuses an event over its `max_payload`, and a run whose
//! `llm.response` or `llm.failure` it refuses ends on a `payload_too_large`
//! `failed` (#828, `publish_failure.rs`). That event is the only one
//! carrying what the call cost. The `failed`'s totals hold the cost too, but
//! no cost report reads a `failed`: they sum the calls' own events
//! (`projection/store/costs.rs`), beside which a run's totals would count
//! every call twice. So `fq costs` missed a call that was made and paid for.
//!
//! So the run publishes, in the refused event's place, a stand-in: the very
//! event less its parts, or less its error message, a provider's long text
//! say. It keeps the same envelope (`event_id`, timestamp, parent and cost)
//! and the same annotations and payload otherwise, with `parts` or
//! `error_message` empty and `parts_withheld` or `error_message_withheld`
//! saying how large the whole event was and the limit it passed. It is a
//! few hundred bytes, as the `failed` is, and every cost report counts it
//! as it counts any `llm.response` or `llm.failure`. Then the run ends on
//! the refusal, as before, and its `failed` chains on from it. Nothing of
//! the answer or the message goes out, rather than a part of it that would
//! say something other than what the call returned.
//!
//! **The row keeps it, in the whole event's place, before it goes out.** A
//! row keeps its call's outcome for a resume to publish again: an
//! `llm.response` until that event's publish returns (issue 1168), an agent
//! turn's `llm.failure` for good (issue 1108), a sampling or elicitation
//! call's until its publish returns (issue 1167). Once the broker has
//! refused the whole event, the row keeps the stand-in instead
//! (`store/stand_in.rs`); the answer or the message stays in the row's
//! `response`. That copy records the refusal the run met, so whatever a
//! resume, or a drop's publish of what the rows keep (issue 1169), finds,
//! the stream and the run agree:
//!
//! - **A stop before the run's row is finished** leaves the run in flight
//!   with that copy. The resume publishes the same event again and ends the
//!   run on the refusal the copy records (`Refused::of_kept`), whatever
//!   limit the broker has come back with. Under a raised limit the whole
//!   event would now fit, and a resume that published it would act as if
//!   the live run had not ended on the refusal: after a response it would go
//!   on with the answer, after a sampling or elicitation call's failure it
//!   would go on past the declined request, and after an agent turn's
//!   failure it would reproduce that failure, ending the run on an
//!   `llm_error` `failed` that carries the message the stream withheld. The
//!   broker drops the second copy inside its duplicate window, and past it
//!   the projection, an upsert on `event_id`, keeps one row.
//! - **The row's copy is not let go** once the stand-in is out. Were it,
//!   that resume would find nothing owed, replay the call's row, and go on.
//! - **A stop before the copy is replaced** (the broker refused the whole
//!   event, and the write that keeps the stand-in failed) leaves the whole
//!   event kept and, because that write comes before the publish, nothing
//!   withheld on the stream. The resume measures it: too large still, it
//!   takes this path; small enough now, it goes out whole, as the stream
//!   then says it may, and the resume does what it does after any kept
//!   event of its kind. After a response the run goes on with the answer.
//!   After a sampling or elicitation call's failure the run goes on past the
//!   declined request. After an agent turn's failure the resume reproduces
//!   the failure, and the run ends on its `failed`. Were the stand-in
//!   published before that write, the stream would say the run ended on the
//!   refusal and then hold the whole event.
//! - **A whole event that did reach the stream** before a stop, under a
//!   broker whose limit was lowered before the resume, is measured too
//!   large; what the resume publishes in its place shares its `event_id`,
//!   so the projection keeps one row for the two.
//! - **A publish of the stand-in that fails** returns its error: the run
//!   stays in flight with the copy kept, for the next start. One the broker
//!   refuses for its size too, under a limit of a few hundred bytes that
//!   `triggered` would have met first, is let be: the run ends on the whole
//!   event's refusal, live or on resume, and the call's cost is in its
//!   `failed` alone.
//! - A run that has ended keeps the copy, and nothing resumes a run that has
//!   ended, so nothing publishes it again.

use tracing::warn;
use uuid::Uuid;

use super::super::publish_failure::Refused;
use super::super::{ReducerRunner, map_store_err};
use crate::events::{Event, EventPayload, LlmFailurePayload, LlmResponsePayload};
use crate::worker::ExecutorError;
use crate::worker::reducer::types::Reducer;

/// A call's outcome less what made it too large for the broker, built
/// before the whole event's publish takes the event. What is withheld is
/// never copied, so a publish that goes through costs a few small clones.
struct StandIn {
    event: Event,
    /// The call's id, which keys its row.
    call_id: Uuid,
}

impl StandIn {
    /// `outcome` less its parts, an `llm.response`, or less its error
    /// message, an `llm.failure`; `None` for any other event.
    fn of(outcome: &Event) -> Option<Self> {
        let (payload, call_id) = match &outcome.payload {
            EventPayload::LlmResponse(response) => (
                EventPayload::LlmResponse(LlmResponsePayload {
                    round: response.round,
                    call_id: response.call_id,
                    parts: Vec::new(),
                    stop_reason: response.stop_reason,
                    usage: response.usage,
                    origin: response.origin.clone(),
                    parts_withheld: None,
                }),
                response.call_id,
            ),
            EventPayload::LlmFailure(failure) => (
                EventPayload::LlmFailure(LlmFailurePayload {
                    round: failure.round,
                    call_id: failure.call_id,
                    model: failure.model.clone(),
                    error_kind: failure.error_kind,
                    error_message: String::new(),
                    duration_ms: failure.duration_ms,
                    usage: failure.usage,
                    origin: failure.origin.clone(),
                    error_message_withheld: None,
                }),
                failure.call_id,
            ),
            _ => return None,
        };
        let event = Event {
            envelope: outcome.envelope.clone(),
            payload,
            annotations: outcome.annotations.clone(),
        };
        Some(Self { event, call_id })
    }

    /// What goes out in the whole event's place, saying why it lacks what
    /// it lacks: `refused`, the broker's answer to the whole event.
    fn saying(mut self, refused: &Refused) -> Event {
        match &mut self.event.payload {
            EventPayload::LlmResponse(response) => {
                response.parts_withheld = Some(refused.withheld_parts());
            }
            EventPayload::LlmFailure(failure) => {
                failure.error_message_withheld = Some(refused.withheld_error_message());
            }
            // `of` builds nothing else.
            _ => {}
        }
        self.event
    }
}

impl<R: Reducer + Send + Sync> ReducerRunner<R> {
    /// Publish `outcome`, a call's `llm.response` or `llm.failure`, on the
    /// run's chain. When the broker refuses it for its size, put out its
    /// stand-in in its place ([`Self::put_out_stand_in`]), then return
    /// that refusal, the whole event's, which ends the run as before
    /// (#828); its `failed` gives the whole event's size, even when the
    /// broker refused the stand-in too.
    ///
    /// Any other error at the stand-in is returned in the refusal's place:
    /// the run is left in flight, with the stand-in kept on its row, and the
    /// resume puts it out (`publish_owed`, `publish_kept_failure`).
    pub(in super::super) async fn publish_outcome(
        &self,
        cursor: &mut Option<Uuid>,
        outcome: Event,
    ) -> Result<(), ExecutorError> {
        let stand_in = StandIn::of(&outcome);
        let err = match self.publish_chained(cursor, outcome).await {
            Err(ExecutorError::Bus(err)) => err,
            other => return other,
        };
        if let (Some(refused), Some(stand_in)) = (Refused::from_error(&err), stand_in) {
            self.put_out_stand_in(cursor, stand_in, &refused).await?;
        }
        Err(ExecutorError::Bus(err))
    }

    /// Put out the stand-in of `outcome`, the call's outcome a row keeps, as
    /// `refused` says the broker will not take it whole, chained to the
    /// parent `outcome` names, as it would have gone out. Returns its id,
    /// for what the run publishes next to chain on from. `None` when it did
    /// not go out, the broker refusing it for its size too, and the run ends
    /// on `refused` all the same; or when `outcome` is neither an
    /// `llm.response` nor an `llm.failure`. Any other error is returned, and
    /// the run is left in flight with its copy kept.
    pub(in super::super) async fn publish_stand_in(
        &self,
        outcome: &Event,
        refused: &Refused,
    ) -> Result<Option<Uuid>, ExecutorError> {
        let Some(stand_in) = StandIn::of(outcome) else {
            return Ok(None);
        };
        let mut published = None;
        self.put_out_stand_in(&mut published, stand_in, refused)
            .await?;
        Ok(published)
    }

    /// Keep `stand_in`, saying `refused`, on its call's row in the whole
    /// event's place, then publish it on `cursor`'s chain. The row keeps it
    /// first, so a copy of it on the stream is always one the row records.
    /// A refusal of it for its size is let be; any other error is returned.
    async fn put_out_stand_in(
        &self,
        cursor: &mut Option<Uuid>,
        stand_in: StandIn,
        refused: &Refused,
    ) -> Result<(), ExecutorError> {
        let call_id = stand_in.call_id.to_string();
        let event = stand_in.saying(refused);
        let event_type = event.payload.event_type();
        self.config
            .store
            .keep_stand_in(&event.envelope.invocation_id.to_string(), &call_id, &event)
            .await
            .map_err(map_store_err)?;
        match self.publish_chained(cursor, event).await {
            Err(ExecutorError::Bus(err)) if Refused::from_error(&err).is_some() => {
                warn!(
                    error = %err,
                    event_type,
                    "the call's outcome is too large for the broker even without what it \
                     withholds; the run ends on the whole event's refusal, with the call's \
                     cost in its failed alone"
                );
                Ok(())
            }
            other => other,
        }
    }
}

#[cfg(test)]
mod tests;
