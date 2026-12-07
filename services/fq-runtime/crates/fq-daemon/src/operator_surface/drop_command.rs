//! `invocation.drop`'s handler: moved out of `operator_registry`, which
//! stands at the function cap, and taking the runner as a
//! [`DriveHalts`], so a test can drive the whole handler with a runner
//! that loses the arm.

use std::sync::Arc;

use fq_edge::wire::WireError;

use super::drop_archive;
use super::drop_halt::{DriveHalts, DropCommandInput, arm_drop_halt};

/// What the drop's handler writes to and asks, besides the runner.
pub(super) struct DropDeps {
    pub(super) bus: fq_runtime::EventBus,
    pub(super) projection: Arc<fq_runtime::control_plane::projection::ProjectionStore>,
    pub(super) control_plane: Arc<fq_runtime::control_plane::store::ControlPlaneStore>,
    /// The worker permits a queued run waits on, which the drop holds.
    pub(super) workers: Arc<fq_runtime::control_plane::dispatcher::WorkerPermits>,
    pub(super) worker_store: Arc<fq_runtime::WorkerStore>,
}

/// Drop `input`'s invocation for the caller `call` names: hold it if it is
/// queued, arm a halt on it if this daemon drives it and `live` is set,
/// say what archive to expect, publish what the run's rows keep for a
/// resume and read its totals, publish the drop, and return the receipt.
pub(super) async fn drop_command(
    deps: &DropDeps,
    runner: &(impl DriveHalts + Sync),
    input: DropCommandInput,
    call: &fq_edge::CallContext,
) -> Result<fq_ops::Receipt, WireError> {
    // Who asked: the principal of the token the call came in
    // on, as the edge hands it; none for a call made in-process,
    // which records nothing (issue 1070).
    let requested_by = call.principal().map(str::to_string);
    // A run queued for a worker permit or deferred for a rate
    // limit is not driven: held from here to the receipt, it
    // cannot start; marked dropped, never; and remembered, for
    // one in the instant of being put down, which nothing holds.
    let queued = deps.workers.hold_for_drop(&input.invocation_id).await;
    // Liveness first: a refused drop must leave no trace, so
    // nothing is published until the halt is armed (or the
    // invocation is known idle). The arm hands back who the
    // halted invocation belongs to, and the write below
    // resolves from that rather than from a projection this
    // daemon may be ahead of — an armed halt and a NotFound
    // can never be the same answer (#107).
    let armed = arm_drop_halt(runner, queued.as_ref(), &input)?;
    let driving_agent = armed.as_ref().map(|armed| armed.agent.clone());
    let archive = drop_archive::after_the_drop(
        &deps.worker_store,
        &deps.control_plane,
        armed
            .as_ref()
            .and_then(|armed| armed.halt.as_ref().map(|halt| halt.row)),
        &input.invocation_id,
    )
    .await;
    let totals = owed_before_the_drop(runner, &input.invocation_id).await?;
    let record = fq_runtime::control_plane::operator::DropRecord {
        reason: input.reason.clone(),
        requested_by,
        archive: Some(archive),
        totals,
    };
    // The edge implementing an op IS the runtime boundary, not a
    // call point to flip.
    // allow-runtime-internals: daemon-side command handler.
    let result = fq_runtime::control_plane::operator::drop_invocation(
        &deps.bus,
        &deps.projection,
        &deps.control_plane,
        &input.invocation_id,
        &record,
        driving_agent.as_ref(),
    )
    .await
    .map_err(|e| match e {
        // allow-runtime-internals: daemon-side error mapping, same handler.
        fq_runtime::control_plane::operator::DropError::UnknownInvocation(id) => {
            WireError::NotFound {
                op: "invocation.drop".into(),
                message: format!("no invocation `{id}`"),
            }
        }
        other => WireError::InvalidInput {
            op: "invocation.drop".into(),
            message: other.to_string(),
        },
    })?;
    // Published: a run halted during its first write marks its
    // row once the write lands (issue 1070).
    if let Some(armed) = armed {
        armed.published();
    }
    if let Some(queued) = queued {
        queued.dropped();
    }
    deps.workers.note_dropped(&input.invocation_id);
    Ok(fq_ops::Receipt {
        // The drop event, named by the identity `event.get`
        // takes — the same `event_id` its listing carries,
        // so the receipt walks to the whole event.
        atoms: vec![fq_ops::AtomRef {
            domain: fq_ops::Domain::Event,
            key: serde_json::json!({ "event_id": result.event_id }),
        }],
        // The position is still here, where being a log
        // coordinate is the point: it is what a gated read
        // passes as `min_seq` for read-your-writes.
        watermarks: [(fq_ops::Domain::Event, result.event_seq)]
            .into_iter()
            .collect(),
    })
}

/// What the run's rows keep for a resume goes out before the drop, and the
/// run's totals come back for the drop to carry (issue 1169): the drop's
/// fold finishes the run's row, and nothing resumes a finished row, so an
/// event the drop left kept would never reach the stream, and its call's
/// cost no cost report. Asked after the hold and the arm, so a queued or
/// deferred run cannot start meanwhile, and the runner says whether it is
/// driving the run. A publish or a read that fails refuses the drop with
/// nothing of it published, and the run is left for a later drop or start.
/// That is the daemon's failure, not the request's, so it is an internal
/// error. A worker store this daemon cannot read refuses every drop of a
/// run it is not driving, one with no rows there included: whether the
/// run's rows keep anything cannot be checked, and a drop that went ahead
/// regardless could end a run with its call's cost on no event.
async fn owed_before_the_drop(
    runner: &(impl DriveHalts + Sync),
    invocation_id: &str,
) -> Result<Option<fq_runtime::events::RecordedTotals>, WireError> {
    let id = uuid::Uuid::parse_str(invocation_id).map_err(|_| WireError::InvalidInput {
        op: "invocation.drop".into(),
        message: format!("invalid invocation id `{invocation_id}`"),
    })?;
    runner.before_drop(id).await.map_err(|err| {
        let message = match &err {
            fq_runtime::ExecutorError::WorkerStore(_) => format!(
                "invocation {id} was not dropped: this daemon's worker store could not be read \
                 or written, so whether the run's rows keep an event for a resume could not be \
                 checked ({err}); nothing of the drop was published, so retry once the worker \
                 store answers"
            ),
            _ => format!(
                "invocation {id} was not dropped: an event the run's rows keep for a resume \
                 could not be published first ({err}); nothing of the drop was published, so \
                 retry once the broker answers"
            ),
        };
        WireError::Internal { message }
    })
}

#[cfg(test)]
mod tests;
