//! What a finished run's rows keep for the stream, published before the
//! sweeper hands the row off (issue 1199).
//!
//! A model call keeps on its WAL row the event that carries what the call
//! cost, its `llm.response` or `llm.failure`, until that event's publish
//! returns (`store/llm_response.rs`, `store/llm_failure.rs`). A resume
//! publishes what a row still keeps, and so does an operator's drop
//! published by the daemon that holds the rows (`runner/before_drop.rs`).
//! Two drops leave it behind:
//!
//! - **a live drop**: the run finishes the step it is on after the drop,
//!   and if that step's own publish fails, its event stays on the call's
//!   row;
//! - **a drop another daemon handled**: that daemon holds no rows and
//!   publishes nothing first.
//!
//! Either way this daemon's fold of the drop marks the run's row finished,
//! no resume comes, and the row is this sweeper's. So before it hands off a
//! row someone else finished, the sweeper asks the runner, which publishes
//! what the run's rows keep by the resume's own code: the very events,
//! under their own `event_id`s, so a copy that had already reached the
//! stream counts once. It asks before the row's stored ending and before
//! `invocation.archived`, and only before the row's first archive: after
//! it, the rows keep nothing more for the stream. A row whose run the
//! runner is still driving waits, since the step under way may yet close a
//! call's row with its event kept; handed off now, the archive's
//! acknowledgement would delete the row before that, and nothing would
//! find the event again.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use tracing::debug;
use uuid::Uuid;

use super::{ArchiveRetryError, ArchiveRetrySweeper};
use crate::worker::ExecutorError;
use crate::worker::store::InvocationStateRow;

/// Whoever drives this worker's runs, as the archive sweeper asks it before
/// it hands off a finished row. The runner is the one implementation.
#[async_trait::async_trait]
pub trait KeptEvents: Send + Sync {
    /// Before `invocation_id`'s finished row is handed off: when someone
    /// else finished it, publish what the run's rows keep for the stream,
    /// or say the run is still being driven. `Err` when a kept event could
    /// not be published, or the rows could not be read: the row must not
    /// be handed off then, and the copy stays on its row.
    async fn before_hand_off(&self, invocation_id: Uuid) -> Result<HandOff, ExecutorError>;
}

/// Whether a finished row may be handed off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandOff {
    /// Nothing the run's rows keep is left for the stream.
    Ready,
    /// The runner is still driving the run: the step it is on may yet keep
    /// an event on a call's row. Hand the row off once the drive has ended.
    Driven,
}

impl ArchiveRetrySweeper {
    /// Ask the runner to publish what `row`'s run keeps for the stream,
    /// before anything of the row's own goes out (the module doc says
    /// why). True when the row may be handed off this pass; false while its
    /// run is driven. A failure to publish or read ends the pass, as any
    /// bus or store failure does, with nothing of the row's own published.
    pub(super) async fn publish_kept(
        &self,
        row: &InvocationStateRow,
        invocation_id: Uuid,
    ) -> Result<bool, ArchiveRetryError> {
        // After the row's first archive its rows keep nothing more for the
        // stream; asking again would publish an agent turn's `llm.failure`,
        // which its row keeps for good, on every pass until the ack.
        if row.archive_status.is_some() {
            return Ok(true);
        }
        match self.kept.before_hand_off(invocation_id).await {
            Ok(HandOff::Ready) => Ok(true),
            Ok(HandOff::Driven) => {
                debug!(
                    invocation_id = %row.invocation_id,
                    "the run whose row was finished is still being driven; handed off once \
                     its drive ends"
                );
                Ok(false)
            }
            Err(ExecutorError::Bus(err)) => Err(ArchiveRetryError::Publish(err.to_string())),
            Err(ExecutorError::WorkerStore(err)) => Err(ArchiveRetryError::Store(err)),
            Err(err) => Err(ArchiveRetryError::Store(err.to_string())),
        }
    }
}

/// The rows this sweeper has left for their runs' drives, each with the
/// last pass that left it, this daemon run.
///
/// The sweeper warns once of a row whose hand-off is unacknowledged past
/// `warn_after_ms`, counted from the row's finishing. A row left for its
/// run's drive has had no hand-off tried: a live drop can finish it while
/// its run is in a model call minutes long. So no pass that leaves it
/// warns, and its age counts from the last pass that left it, the time
/// from which the hand-off could first be tried. Only a control plane that
/// is slow to acknowledge then sets off the warning, as before. Kept in
/// memory, as a drive is: a new run of the daemon drives nothing from
/// before it.
#[derive(Debug, Default)]
pub(super) struct LeftForDrives(Mutex<HashMap<String, i64>>);

impl LeftForDrives {
    /// This pass, at `at_ms`, left `invocation_id`'s row for its drive.
    pub(super) fn note(&self, invocation_id: &str, at_ms: i64) {
        self.lock().insert(invocation_id.to_string(), at_ms);
    }

    /// When the warning's age counts from for the row of `invocation_id`,
    /// finished at `terminal_at_ms`: the later of that and the last pass
    /// that left it for its drive.
    pub(super) fn warn_from(&self, invocation_id: &str, terminal_at_ms: i64) -> i64 {
        self.lock()
            .get(invocation_id)
            .map_or(terminal_at_ms, |left_ms| terminal_at_ms.max(*left_ms))
    }

    /// Forget every row the store no longer lists as awaiting its archive.
    pub(super) fn retain_pending(&self, pending: &HashSet<&str>) {
        self.lock().retain(|id, _| pending.contains(id.as_str()));
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, i64>> {
        self.0.lock().expect("left-for-drives lock poisoned")
    }
}

/// No runner beside the sweeper: for tests of the sweeper alone, and for
/// harnesses whose runs are driven by runners of their own. It drives
/// nothing and publishes nothing, so every row is ready.
#[cfg(any(test, feature = "test-support"))]
pub struct NoRunner;

#[cfg(any(test, feature = "test-support"))]
#[async_trait::async_trait]
impl KeptEvents for NoRunner {
    async fn before_hand_off(&self, _: Uuid) -> Result<HandOff, ExecutorError> {
        Ok(HandOff::Ready)
    }
}
