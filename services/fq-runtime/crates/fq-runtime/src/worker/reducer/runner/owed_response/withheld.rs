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
//! **Counted once.** It carries the whole event's `event_id`, and the call's
//! row goes on keeping the whole event, as a row keeps any `llm.response`
//! until that event's own publish returns:
//!
//! - A stop after it went out and before the run's row is finished leaves
//!   the run in flight. The resume measures the kept event before it
//!   publishes it (`publish_owed`), finds it still too large, publishes the
//!   same event less its parts again, and ends the run on the same refusal.
//!   The broker drops the second copy inside its duplicate window, and past
//!   it the projection, an upsert on `event_id`, keeps one row (issue 1168
//!   says the same of any copy published again).
//! - Were the row to let its copy go once the event less its parts is out,
//!   that resume would find nothing owed, replay the call's row, and go on
//!   with an answer the stream never held, where the live run ended.
//! - A whole event that did reach the stream, before a stop and under a
//!   broker whose limit was lowered before the resume, shares its
//!   `event_id` with what that resume publishes in its place: the
//!   projection keeps one row for the two.
//! - A run that has ended keeps the whole event on its row, and nothing
//!   resumes a run that has ended, so nothing publishes it again.

use uuid::Uuid;

use super::super::ReducerRunner;
use super::super::publish_failure::Refused;
use crate::events::{Event, EventPayload, LlmResponsePayload};
use crate::worker::ExecutorError;
use crate::worker::reducer::types::Reducer;

/// A call's `llm.response` less its parts, built before the whole event's
/// publish takes the event. The parts are never copied, so a publish that
/// goes through costs a few small clones.
struct WithoutParts(Event);

impl WithoutParts {
    /// `response` less its parts; `None` when it is not an `llm.response`.
    fn of(response: &Event) -> Option<Self> {
        let EventPayload::LlmResponse(payload) = &response.payload else {
            return None;
        };
        Some(Self(Event {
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
        }))
    }

    /// What goes out in the whole event's place, saying why its parts are
    /// not there: `refused`, the broker's answer to the whole event.
    fn saying(mut self, refused: &Refused) -> Event {
        if let EventPayload::LlmResponse(payload) = &mut self.0.payload {
            payload.parts_withheld = Some(refused.withheld_parts());
        }
        self.0
    }
}

impl<R: Reducer + Send + Sync> ReducerRunner<R> {
    /// Publish `response`, a call's `llm.response`, on the run's chain. When
    /// the broker refuses it for its size, publish it less its parts in its
    /// place, then return the refusal, which ends the run as before (#828).
    ///
    /// A publish of the event less its parts that fails returns its own
    /// error. A broker that is away leaves the run in flight, and the resume
    /// publishes it (`publish_owed`). A broker that refuses it for its size
    /// too, a limit of a few hundred bytes that `triggered` would have met
    /// first, ends the run on that refusal, with the call's cost in its
    /// `failed` alone.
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
            self.publish_chained(cursor, without_parts.saying(&refused))
                .await?;
        }
        Err(ExecutorError::Bus(err))
    }

    /// Publish `response`, the whole `llm.response` a row keeps, less its
    /// parts, as `refused` says the broker will not take it whole: chained
    /// to the parent `response` names, as it would have gone out. Returns
    /// its id, for what the run publishes next to chain on from; `None`
    /// when `response` is not an `llm.response`, and nothing goes out.
    pub(super) async fn publish_without_parts(
        &self,
        response: &Event,
        refused: &Refused,
    ) -> Result<Option<Uuid>, ExecutorError> {
        let Some(without_parts) = WithoutParts::of(response) else {
            return Ok(None);
        };
        let mut published = None;
        self.publish_chained(&mut published, without_parts.saying(refused))
            .await?;
        Ok(published)
    }
}

#[cfg(test)]
mod tests;
