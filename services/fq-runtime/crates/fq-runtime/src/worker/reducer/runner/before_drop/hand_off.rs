//! What a finished run's rows keep, published before the archive sweeper
//! hands the row off (issue 1199).
//!
//! A drop published by the daemon that holds the run's rows publishes what
//! they keep first (`before_drop`). Two drops do not, and leave a call's
//! `llm.response` or `llm.failure` on its row, with the call's cost on no
//! event: a live drop, whose run finishes the step it is on after the drop
//! and whose step's own publish can then fail, and a drop another daemon
//! handled, which holds no rows. This daemon's fold of either marks the
//! run's row finished, so no resume comes. Its archive sweeper asks here,
//! before it hands the row off, and this publishes what the rows keep by
//! the same code as `before_drop`, the resume's own.
//!
//! **Which rows.** A row someone else finished: terminal, with no ending of
//! the run's own stored in it, since a run writes every ending of its own
//! into its row before it publishes it (`own_row.rs`). A run that ended by
//! itself published its calls' events before its ending; its rows keep only
//! what went out, an agent turn's `llm.failure` or a response's stand-in
//! without its parts (issue 1017), or an event the broker refused for its
//! size, on which the run ended (#828).
//!
//! **Not while the run is driven.** The run a live drop stopped finishes
//! its step after the drop's mark, and may keep an event on a call's row
//! as it does. So while this runner drives the run, nothing is published,
//! and the sweeper waits. The row is read before the drive is looked for,
//! and a finished row never goes back in flight, so a drive that begins
//! after the look is a resume, which finds the row finished and publishes
//! nothing; one that began before it is seen.
//!
//! **Why it counts once.** Each event is the very one the row keeps, with
//! its `event_id`. A copy that had already reached the stream (a lost
//! acknowledgement, a resume or a drop that published it before the drop's
//! mark) is dropped by the broker inside its 120 s duplicate window, and
//! the projection, an upsert on `event_id`, keeps one row past it, which is
//! what every cost query sums. An `llm.response`, or a sampling or
//! elicitation call's `llm.failure`, is let go from its row once out, so
//! it is not published again; an agent turn's `llm.failure` is kept for
//! good, and the sweeper asks only before the row's first archive.
//!
//! **An event too large for the broker.** The resume's code puts a kept
//! `llm.response` out without its parts, with the call's cost (issue
//! 1017), then ends the run on the refusal's `failed` (#828). This run has
//! ended: the mark that would end it lands on nothing, and the code says so
//! with `FinishedElsewhere`, publishing no `failed`. The row keeps the copy
//! without its parts, as every row of a withheld response does, and is
//! handed off. A kept `llm.failure` too large for the broker has no such
//! stand-in, and stays on its row; a long provider error, the one way to
//! make one, carries no usage.

use tracing::warn;
use uuid::Uuid;

use super::super::{ReducerRunner, map_store_err};
use crate::agent::AgentId;
use crate::worker::reducer::rounds::totals_of_wal_rows;
use crate::worker::reducer::types::Reducer;
use crate::worker::{ExecutorError, HandOff, KeptEvents};

#[async_trait::async_trait]
impl<R: Reducer + Send + Sync> KeptEvents for ReducerRunner<R> {
    /// Before the archive sweeper hands off `invocation_id`'s row: publish
    /// every event the run's rows keep for a resume, when someone else
    /// finished the row and this runner is not driving the run (the module
    /// doc says which rows). `Driven` while it is; `Ready` once nothing is
    /// left to publish, and for every other row. `Err` when a kept event
    /// could not be published, or the rows could not be read: the copy
    /// stays on its row, for the sweeper's next pass.
    async fn before_hand_off(&self, invocation_id: Uuid) -> Result<HandOff, ExecutorError> {
        let inv_str = invocation_id.to_string();
        let store = &self.config.store;
        let row = store
            .get_invocation_state(&inv_str)
            .await
            .map_err(map_store_err)?;
        let Some(row) =
            row.filter(|row| row.terminal_at.is_some() && row.terminal_outcome.is_none())
        else {
            return Ok(HandOff::Ready);
        };
        if self.live.is_active(&invocation_id) {
            return Ok(HandOff::Driven);
        }
        let Ok(agent_id) = AgentId::new(row.agent_id.clone()) else {
            warn!(
                invocation_id = %invocation_id,
                agent_id = %row.agent_id,
                "the finished run's row names no valid agent, so it was written by hand; \
                 nothing its rows keep is published"
            );
            return Ok(HandOff::Ready);
        };
        let llms = store
            .list_llm_dispatches_for_invocation(&inv_str)
            .await
            .map_err(map_store_err)?;
        let tools = store
            .list_tool_dispatches_for_invocation(&inv_str)
            .await
            .map_err(map_store_err)?;
        let totals = totals_of_wal_rows(&llms, &tools);
        match self
            .publish_kept(&agent_id, invocation_id, &llms, &tools, totals)
            .await
        {
            Ok(()) => Ok(HandOff::Ready),
            // The refusal's `failed` found the row finished (module doc).
            Err(ExecutorError::FinishedElsewhere { .. }) => {
                warn!(
                    invocation_id = %invocation_id,
                    "an event the finished run's rows keep is larger than the broker's \
                     max_payload (an llm.response goes out without its parts, with its cost; \
                     an llm.failure stays on its row); the run has ended, so it does not end \
                     on the refusal, and its row is handed off"
                );
                Ok(HandOff::Ready)
            }
            Err(err) => Err(err),
        }
    }
}
