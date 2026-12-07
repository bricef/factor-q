//! A model call's `llm.response` too large for the broker goes out without
//! its parts, carrying the call's cost (issue 1017).
//!
//! The broker refuses an event over its `max_payload`, and a run whose
//! `llm.response` it refuses ends on a `payload_too_large` `failed` (#828,
//! `publish_failure.rs`). That event is the only one carrying what the call
//! cost. The `failed`'s totals hold the cost too, but no cost report reads a
//! `failed`: they sum the calls' own events (`projection/store/costs.rs`),
//! beside which a run's totals would count every call twice. So `fq costs`
//! missed a call that was made and paid for.
//!
//! So the run publishes, in the refused event's place, the very event less
//! its parts: the same envelope (`event_id`, timestamp, parent and cost),
//! the same annotations, round, stop reason, usage and origin, with `parts`
//! empty and `parts_withheld` saying how large the whole event was and the
//! limit it passed. It is a few hundred bytes, as the `failed` is, and every
//! cost report counts it as it counts any `llm.response`. Then the run ends
//! on the refusal, as before, and its `failed` chains on from it. Nothing of
//! the answer goes out, rather than a part of it that would say something
//! other than what the model said.
//!
//! **The row keeps it, in the whole event's place, before it goes out.** A
//! row keeps its call's `llm.response` until that event's publish returns,
//! for a resume to publish again (issue 1168). Once the broker has refused
//! the whole event, the row keeps the event without its parts instead; the
//! answer stays in the row's `response`. That copy records the refusal the
//! run met, so whatever a resume finds, the stream and the run agree:
//!
//! - **A stop before the run's row is finished** leaves the run in flight
//!   with that copy. The resume publishes the same event again and ends the
//!   run on the refusal the copy records (`publish_owed`,
//!   `Refused::recorded_on`), whatever limit the broker has come back with.
//!   Under a raised limit the whole event would now fit, and a resume that
//!   published it would go on with an answer the stream already says it
//!   does not hold. The broker drops the second copy inside its duplicate
//!   window, and past it the projection, an upsert on `event_id`, keeps one
//!   row.
//! - **The row's copy is not let go** once this event is out. Were it, that
//!   resume would find nothing owed, replay the call's row, and go on with
//!   the answer.
//! - **A stop before the copy is replaced** (the broker refused the whole
//!   event, and the write failed) leaves the whole event kept and nothing
//!   withheld on the stream. The resume measures it: too large still, it
//!   takes this path; small enough now, it goes out whole, and the run goes
//!   on, as the stream then says it may.
//! - **A whole event that did reach the stream** before a stop, under a
//!   broker whose limit was lowered before the resume, is measured too
//!   large; what the resume publishes in its place shares its `event_id`,
//!   so the projection keeps one row for the two.
//! - **A publish of this event that fails** returns its error: the run stays
//!   in flight with the copy kept, for the next start. One the broker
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
use crate::events::{Event, EventPayload, LlmResponsePayload};
use crate::worker::ExecutorError;
use crate::worker::reducer::types::Reducer;

/// A call's `llm.response` less its parts, built before the whole event's
/// publish takes the event. The parts are never copied, so a publish that
/// goes through costs a few small clones.
struct WithoutParts {
    event: Event,
    /// The call's id, which keys its row.
    call_id: Uuid,
}

impl WithoutParts {
    /// `response` less its parts; `None` when it is not an `llm.response`.
    fn of(response: &Event) -> Option<Self> {
        let EventPayload::LlmResponse(payload) = &response.payload else {
            return None;
        };
        let event = Event {
            envelope: response.envelope.clone(),
            payload: EventPayload::LlmResponse(LlmResponsePayload {
                round: payload.round,
                call_id: payload.call_id,
                parts: Vec::new(),
                stop_reason: payload.stop_reason,
                usage: payload.usage,
                origin: payload.origin.clone(),
                parts_withheld: None,
            }),
            annotations: response.annotations.clone(),
        };
        Some(Self {
            event,
            call_id: payload.call_id,
        })
    }

    /// What goes out in the whole event's place, saying why its parts are
    /// not there: `refused`, the broker's answer to the whole event.
    fn saying(mut self, refused: &Refused) -> Event {
        if let EventPayload::LlmResponse(payload) = &mut self.event.payload {
            payload.parts_withheld = Some(refused.withheld_parts());
        }
        self.event
    }
}

impl<R: Reducer + Send + Sync> ReducerRunner<R> {
    /// Publish `response`, a call's `llm.response`, on the run's chain. When
    /// the broker refuses it for its size, put it out less its parts in its
    /// place ([`Self::put_out_without_parts`]), then return that refusal,
    /// the whole event's, which ends the run as before (#828); its `failed`
    /// gives the whole event's size, even when the broker refused the event
    /// without its parts too.
    ///
    /// Any other error at the event without its parts is returned in the
    /// refusal's place: the run is left in flight, with that event kept on
    /// its row, and the resume puts it out (`publish_owed`).
    pub(super) async fn publish_response(
        &self,
        cursor: &mut Option<Uuid>,
        response: Event,
    ) -> Result<(), ExecutorError> {
        let without_parts = WithoutParts::of(&response);
        let err = match self.publish_chained(cursor, response).await {
            Err(ExecutorError::Bus(err)) => err,
            other => return other,
        };
        if let (Some(refused), Some(without_parts)) = (Refused::from_error(&err), without_parts) {
            self.put_out_without_parts(cursor, without_parts, &refused)
                .await?;
        }
        Err(ExecutorError::Bus(err))
    }

    /// Put out `response`, the `llm.response` a row keeps, less its parts,
    /// as `refused` says the broker will not take it whole, chained to the
    /// parent `response` names, as it would have gone out. Returns its id,
    /// for what the run publishes next to chain on from. `None` when it did
    /// not go out, the broker refusing it for its size too, and the run ends
    /// on `refused` all the same; or when `response` is not an
    /// `llm.response`. Any other error is returned, and the run is left in
    /// flight with its copy kept.
    pub(super) async fn publish_without_parts(
        &self,
        response: &Event,
        refused: &Refused,
    ) -> Result<Option<Uuid>, ExecutorError> {
        let Some(without_parts) = WithoutParts::of(response) else {
            return Ok(None);
        };
        let mut published = None;
        self.put_out_without_parts(&mut published, without_parts, refused)
            .await?;
        Ok(published)
    }

    /// Keep `without_parts`, saying `refused`, on its call's row in the
    /// whole event's place, then publish it on `cursor`'s chain. The row
    /// keeps it first, so a copy of it on the stream is always one the row
    /// records. A refusal of it for its size is let be; any other error is
    /// returned.
    async fn put_out_without_parts(
        &self,
        cursor: &mut Option<Uuid>,
        without_parts: WithoutParts,
        refused: &Refused,
    ) -> Result<(), ExecutorError> {
        let call_id = without_parts.call_id.to_string();
        let event = without_parts.saying(refused);
        self.config
            .store
            .keep_llm_response_without_parts(
                &event.envelope.invocation_id.to_string(),
                &call_id,
                &event,
            )
            .await
            .map_err(map_store_err)?;
        match self.publish_chained(cursor, event).await {
            Err(ExecutorError::Bus(err)) if Refused::from_error(&err).is_some() => {
                warn!(
                    error = %err,
                    "the llm.response without its parts is too large for the broker too; \
                     the run ends on the whole response's refusal, with the call's cost \
                     in its failed alone"
                );
                Ok(())
            }
            other => other,
        }
    }
}

#[cfg(test)]
mod tests;
