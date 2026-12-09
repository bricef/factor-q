//! An operator's drop of a run whose failed agent turn's `llm.failure` went
//! out without its error message (issues 1169 and 1202).
//!
//! A drop of a run in flight that no drive holds publishes, before it goes
//! out, what the run's rows keep, by the resume's own code (`before_drop`,
//! `publish_kept_failure`). A row that keeps the failure without its error
//! message records the refusal the live run met, so the drop ends the run
//! on it as a resume would, whatever limit the broker has by then.

use super::resume::stopped_before_the_runs_mark;
use super::*;

/// **Red before issue 1202.** The failure went out without its error
/// message, the daemon stopped before the run's mark, and the broker came
/// back with a limit the whole failure fits under. The operator drops the
/// run. Before the drop goes out, the same event without its error message
/// is published again and the run ends on the refusal; the drop carries no
/// totals, since the run's own `failed` does, and the call's cost is
/// counted once.
#[tokio::test]
async fn a_drop_ends_the_run_on_the_refusal_its_row_records() {
    let (world, broker) = a_world(Limit::UnderTheText).await;
    stopped_before_the_runs_mark(&world, world.run_with(&model())).await;
    let whole = the_whole_failure(&broker);
    let from = world.sink.events().len();

    broker.set(Limit::Raised);
    let totals = world
        .runner
        .before_drop(world.invocation_id())
        .await
        .expect("the drop may go out");
    assert!(
        totals.is_none(),
        "the run's own failed carries its totals: {totals:?}"
    );
    let events = world.sink.events();
    assert_eq!(
        kinds(&events[from..]),
        ["llm_failure", "failed", "invocation_archived"],
        "what goes out before the drop"
    );
    let copies = copies_in_its_place(&events, &whole, limit_under(&whole));
    assert_eq!(copies.len(), 2, "the same event without its message, again");
    assert_the_run_ended_on_the_refusal(&events, &whole, &copies[1], billed());
    assert!(
        world
            .store
            .find_in_flight_invocations()
            .await
            .unwrap()
            .is_empty(),
        "the run has ended"
    );
    assert_the_cost_reports_count_each_call_once(&world, &events, billed(), 1, PROMPT).await;
}
