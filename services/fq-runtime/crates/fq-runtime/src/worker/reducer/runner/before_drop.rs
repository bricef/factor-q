//! What an operator's drop owes the stream before it goes out (issue 1169).
//!
//! A model call keeps on its WAL row the event that carries what the call
//! cost: an agent turn's `llm.failure` for good (issue 1108), its
//! `llm.response` (issue 1168), or a sampling or elicitation call's
//! `llm.failure` (issue 1167), until that event's publish returns. A run
//! whose drive ended at
//! that publish, to a bus fault or a stop, is left in flight with the
//! call's cost on no event, and a resume publishes what the row keeps
//! before the run goes on. A drop ends the run instead: its fold marks the
//! row finished, and nothing resumes a finished row. So the drop publishes
//! what the rows keep first, by the resume's own code (`publish_owed` and
//! `publish_kept_failure`), the very events with their `event_id`s, and
//! they count once as a resume's copies do (`store/llm_response.rs` and
//! `store/llm_failure.rs` say how).
//!
//! The drop also carries the run's totals, read from the same rows by the
//! rule a resume and the archive sweeper read them by
//! (`totals_of_wal_rows`), where before it carried none.
//!
//! **Only for a run whose rows are still:** in flight on this worker, and
//! not driven by this runner. A run in flight here that no drive holds, a
//! run deferred for a rate limit or queued for a worker permit, which the
//! drop holds before it asks, or one whose drive ended at a fault, does not
//! move again before the drop's fold finishes its row; its rows are the
//! run's last word. The others say nothing of their totals:
//!
//! - **a run this runner is driving**, whose drop has armed a halt on it:
//!   the drop goes out before the run takes the halt, at its next step
//!   boundary, and the step it is on finishes after the drop. A call under
//!   way then closes its row with its cost and publishes its own event, as
//!   every live call does, so totals read at the drop would be short by
//!   that step, with nothing to say so;
//! - **a run whose row is finished**, which has ended: its own ending
//!   carries its totals, and its rows keep nothing a resume would publish;
//! - **a run with no row here**: one this worker never started, or one
//!   whose finished row was handed off and deleted, or another daemon's.
//!
//! What the first and last leave behind, an event a live drop's step kept
//! when its own publish failed, or one kept on the rows of the daemon that
//! did not publish the drop, is published by that daemon's archive sweeper
//! once the drop's fold has finished the row (`before_drop/hand_off.rs`,
//! issue 1199).
//!
//! A child of `runner.rs`, as `owed_response.rs` is, so the publishing code
//! is the resume's own.

use tracing::warn;
use uuid::Uuid;

use super::replay::agent_turn_llm_rows;
use super::{ReducerRunner, map_store_err};
use crate::agent::AgentId;
use crate::events::{FailureKind, InvocationTotals, RecordedTotals};
use crate::worker::ExecutorError;
use crate::worker::reducer::rounds::totals_of_wal_rows;
use crate::worker::reducer::types::Reducer;
use crate::worker::store::{DispatchStatus, LlmDispatchRow, ToolDispatchRow};

impl<R: Reducer + Send + Sync> ReducerRunner<R> {
    /// Before an operator's drop of `invocation_id` goes out: publish every
    /// event the run's rows keep for a resume, and return the run's totals
    /// as those rows record them, for the drop to carry. `None` for a run
    /// whose rows are not still (the module doc says which), for which
    /// nothing is published, and for a run that a kept event too large for
    /// the broker has just ended, on the refusal's `failed`, as a resume
    /// would have ended it: that is the run's own ending, carrying the same
    /// totals, and the drop's fold records the request beside it.
    ///
    /// `Err` when a kept event could not be published, or the rows could
    /// not be read: the drop must not go out then, or the event would be
    /// lost with the run, so the caller refuses it with nothing published,
    /// and the run is left for the next drop or the next start. A copy
    /// whose publish failed stays on its row.
    pub async fn before_drop(
        &self,
        invocation_id: Uuid,
    ) -> Result<Option<RecordedTotals>, ExecutorError> {
        if self.live.is_active(&invocation_id) {
            return Ok(None);
        }
        let inv_str = invocation_id.to_string();
        let row = self
            .config
            .store
            .get_invocation_state(&inv_str)
            .await
            .map_err(map_store_err)?;
        let Some(row) = row.filter(|row| row.terminal_at.is_none()) else {
            return Ok(None);
        };
        let Ok(agent_id) = AgentId::new(row.agent_id.clone()) else {
            warn!(
                invocation_id = %invocation_id,
                agent_id = %row.agent_id,
                "the dropped run's row names no valid agent, so it was written by hand; \
                 nothing it keeps is published, and its drop says nothing of its totals"
            );
            return Ok(None);
        };
        let llms = self
            .config
            .store
            .list_llm_dispatches_for_invocation(&inv_str)
            .await
            .map_err(map_store_err)?;
        let tools = self
            .config
            .store
            .list_tool_dispatches_for_invocation(&inv_str)
            .await
            .map_err(map_store_err)?;
        let totals = totals_of_wal_rows(&llms, &tools);
        match self
            .publish_kept(&agent_id, invocation_id, &llms, &tools, totals)
            .await
        {
            Ok(()) => Ok(Some(totals.into())),
            Err(ExecutorError::InvocationFailed {
                kind: FailureKind::PayloadTooLarge,
                ..
            }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Publish what the run's rows keep, as a resume does: every
    /// `llm.response` and every sampling or elicitation call's
    /// `llm.failure` still kept (`publish_owed`), letting each go once it
    /// is out, then the `llm.failure` of an agent turn whose failure the
    /// run's ending has not reproduced (`owed_failure`). The two never name
    /// the same row. Each goes out under its own parent, as it did the
    /// first time.
    async fn publish_kept(
        &self,
        agent_id: &AgentId,
        invocation_id: Uuid,
        llms: &[LlmDispatchRow],
        tools: &[ToolDispatchRow],
        totals: InvocationTotals,
    ) -> Result<(), ExecutorError> {
        self.publish_owed(agent_id, invocation_id, llms, tools)
            .await?;
        if let Some(failed) = owed_failure(llms) {
            let mut cursor = None;
            self.publish_kept_failure(&mut cursor, agent_id, invocation_id, failed, totals)
                .await?;
        }
        Ok(())
    }
}

/// The failed call whose `llm.failure` may not be on the stream, by the
/// rule a resume finds the failure it reproduces by (`resume` in
/// `runner.rs`): an agent turn whose row closed failed, with no deferral
/// stamped on it. Such a failure ends its run, so a run still in flight
/// has at most one, wherever its row sits among the others; the rule does
/// not read the rows' order, which their wall-clock `intent_at` would make
/// wrong across a step of the clock. A deferral is stamped on its row only
/// after the call's `llm.failure` went out.
///
/// A sampling or elicitation call's failure is not one of these: it does
/// not end the run, and its row lets its event go once it is out (issue
/// 1167). One its row still keeps is `publish_owed`'s, as on resume, and
/// a row closed before that fix may keep one that went out, which this
/// rule would publish again.
fn owed_failure(llms: &[LlmDispatchRow]) -> Option<&LlmDispatchRow> {
    agent_turn_llm_rows(llms).find(|row| {
        row.status == DispatchStatus::Completed
            && row.is_error == Some(true)
            && row.deferred_at.is_none()
    })
}

// What the rows of a run someone else finished keep, published before the
// archive sweeper hands the row off (issue 1199).
mod hand_off;

#[cfg(test)]
mod tests;
