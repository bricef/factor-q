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

/// An agent turn that failed, with nothing decided on it, ended its run's
/// drive before the run's `failed`: its `llm.failure` may not be on the
/// stream.
#[test]
fn a_failed_agent_turn_owes_its_failure() {
    assert_eq!(
        owed(&[agent(Call::Answered), agent(Call::Failed)]).as_deref(),
        Some("call-1")
    );
}

/// The rows come in the order of their wall-clock `intent_at`, which a
/// step of the clock can turn round: the failed turn, the run's last call,
/// sorts before the answered one. It is owed all the same.
#[test]
fn a_failed_agent_turn_is_owed_wherever_the_clock_put_it() {
    assert_eq!(
        owed(&[agent(Call::Failed), agent(Call::Answered)]).as_deref(),
        Some("call-0")
    );
    assert_eq!(
        owed(&[agent(Call::Failed), agent(Call::Dispatched)]).as_deref(),
        Some("call-0")
    );
}

/// A sampling or elicitation call's failure ends no run: one its row still
/// keeps is `publish_owed`'s, as on resume, and this rule leaves it,
/// wherever it sits.
#[test]
fn a_sampling_or_elicitation_failure_is_not_this_rules() {
    assert_eq!(owed(&[agent(Call::Answered), sampling(Call::Failed)]), None);
    assert_eq!(owed(&[sampling(Call::Failed), agent(Call::Answered)]), None);
    assert_eq!(
        owed(&[(
            Call::Failed,
            LlmCallOrigin::Elicitation {
                server: "sim-server".to_string(),
            },
        )]),
        None
    );
}

/// A run whose turns answered, or whose last turn has no outcome on
/// record, owes no failure.
#[test]
fn a_run_with_no_failed_turn_is_owed_nothing() {
    assert_eq!(
        owed(&[agent(Call::Answered), agent(Call::Dispatched)]),
        None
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
