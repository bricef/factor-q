//! What a model call's row keeps in place of its outcome when the broker
//! refused that event for its size (issues 1017 and 1202).
//!
//! A row keeps its call's outcome, the event carrying what the call cost,
//! for a resume to publish again: a successful call's `llm.response` until
//! its publish returns (`llm_response.rs`), a failed call's `llm.failure`
//! for good, or until its publish returns for a sampling or elicitation
//! call (`llm_failure.rs`). When the broker refuses that event for its
//! size, the run puts out a stand-in, the very event less what made it too
//! large (an `llm.response` less its parts, an `llm.failure` less its error
//! message), and the row keeps the stand-in in the whole event's place,
//! before it goes out. The answer or the message stays in the row's
//! `response`. The stand-in records the refusal, which tells a resume that
//! the call's outcome on the stream is that refusal, whatever limit the
//! broker has by then (`runner/owed_response/withheld.rs`).

use super::{WorkerStore, WorkerStoreError};
use crate::events::{Event, EventPayload};

impl WorkerStore {
    /// The broker refused the call's outcome for its size: the row keeps
    /// `stand_in`, what goes out in its place, in the column that keeps an
    /// event of its type, `response_event` for an `llm.response` and
    /// `failure_event` for an `llm.failure`, before it goes out. A row that
    /// keeps nothing there, its event out and let go, is left as it is. Any
    /// other event is refused as malformed: no row keeps one.
    pub async fn keep_stand_in(
        &self,
        invocation_id: &str,
        request_id: &str,
        stand_in: &Event,
    ) -> Result<(), WorkerStoreError> {
        let sql = match &stand_in.payload {
            EventPayload::LlmResponse(_) => {
                "UPDATE llm_dispatch SET response_event = ? \
                 WHERE invocation_id = ? AND request_id = ? AND response_event IS NOT NULL"
            }
            EventPayload::LlmFailure(_) => {
                "UPDATE llm_dispatch SET failure_event = ? \
                 WHERE invocation_id = ? AND request_id = ? AND failure_event IS NOT NULL"
            }
            other => {
                return Err(WorkerStoreError::Malformed(format!(
                    "a call's row keeps no {} in place of its outcome",
                    other.event_type()
                )));
            }
        };
        let encoded = serde_json::to_string(stand_in)
            .map_err(|err| WorkerStoreError::Malformed(err.to_string()))?;
        sqlx::query(sql)
            .bind(encoded)
            .bind(invocation_id)
            .bind(request_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}
