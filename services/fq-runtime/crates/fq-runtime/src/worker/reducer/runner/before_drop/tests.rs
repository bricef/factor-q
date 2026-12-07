//! `owed_failure`: the failed call whose kept `llm.failure` a drop
//! publishes (issue 1169).

use super::*;
use crate::events::LlmCallOrigin;

/// What a call's row became.
#[derive(Clone, Copy)]
enum Call {
    /// Answered.
    Answered,
    /// Failed, and nothing was decided on it.
    Failed,
    /// Failed with the 429 a deferral was decided on.
    Deferred,
    /// Handed to the provider, with no outcome on record.
    Dispatched,
}

/// The run's calls, in the order they began, each from `origin`.
fn rows(calls: &[(Call, LlmCallOrigin)]) -> Vec<LlmDispatchRow> {
    calls
        .iter()
        .enumerate()
        .map(|(n, (call, origin))| {
            let at = 1_000 + 10 * n as i64;
            let completed = !matches!(call, Call::Dispatched);
            LlmDispatchRow {
                invocation_id: "run".to_string(),
                request_id: format!("call-{n}"),
                model: "claude-haiku".to_string(),
                status: if completed {
                    DispatchStatus::Completed
                } else {
                    DispatchStatus::Dispatched
                },
                request_payload: "{}".to_string(),
                response: completed.then(|| "{}".to_string()),
                cost_usd: completed.then_some(0.001),
                origin: origin.clone(),
                is_error: completed.then_some(!matches!(call, Call::Answered)),
                intent_at: at,
                dispatched_at: Some(at + 1),
                completed_at: completed.then_some(at + 2),
                seq: completed.then_some(n as i64),
                deferred_at: matches!(call, Call::Deferred).then_some(at + 3),
            }
        })
        .collect()
}

fn agent(call: Call) -> (Call, LlmCallOrigin) {
    (call, LlmCallOrigin::AgentTurn)
}

fn sampling(call: Call) -> (Call, LlmCallOrigin) {
    (
        call,
        LlmCallOrigin::Sampling {
            server: "sim-server".to_string(),
        },
    )
}

/// The request id of the call `owed_failure` names in `calls`.
fn owed(calls: &[(Call, LlmCallOrigin)]) -> Option<String> {
    owed_failure(&rows(calls)).map(|row| row.request_id.clone())
}

/// The last call failed, and nothing was decided on it: its `llm.failure`
/// may not be on the stream, whatever asked for the call.
#[test]
fn a_last_call_that_failed_owes_its_failure() {
    assert_eq!(
        owed(&[agent(Call::Answered), agent(Call::Failed)]).as_deref(),
        Some("call-1")
    );
    assert_eq!(
        owed(&[agent(Call::Answered), sampling(Call::Failed)]).as_deref(),
        Some("call-1"),
        "a sampling call's failure ends no run, and its publish can still be the last"
    );
}

/// A failed call before the last went out before the run went on: its
/// row keeps its event for good, and a drop does not publish it again.
#[test]
fn an_earlier_failure_is_owed_nothing() {
    assert_eq!(
        owed(&[sampling(Call::Failed), agent(Call::Answered)]),
        None,
        "the last call answered"
    );
    assert_eq!(
        owed(&[sampling(Call::Failed), agent(Call::Dispatched)]),
        None,
        "the last call has no outcome on record"
    );
}

/// The deferral's 429 went out before the deferral was stamped on its row.
#[test]
fn a_deferrals_failure_is_owed_nothing() {
    assert_eq!(owed(&[agent(Call::Answered), agent(Call::Deferred)]), None);
}

/// A run with no call owes nothing.
#[test]
fn a_run_with_no_call_is_owed_nothing() {
    assert_eq!(owed(&[]), None);
}
