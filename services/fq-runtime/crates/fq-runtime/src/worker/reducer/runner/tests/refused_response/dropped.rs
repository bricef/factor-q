//! An operator's drop of a run whose response went out without its parts
//! (issues 1017 and 1169).
//!
//! A drop of a run in flight that no drive holds publishes, before it goes
//! out, what the run's rows keep, by the resume's own code
//! (`before_drop`, `publish_owed`). A row that keeps the response without
//! its parts records the refusal the live run met, so the drop ends the run
//! on it as a resume would, whatever limit the broker has by then.

use super::resume::stopped_before_the_runs_mark;
use super::*;

/// The response went out without its parts, the daemon stopped before the
/// run's mark, and the broker came back with a limit the whole response
/// fits under. The operator drops the run. Before the drop goes out, the
/// same event without its parts is published again and the run ends on the
/// refusal; the drop carries no totals, since the run's own `failed` does,
/// and the call's cost is counted once.
#[tokio::test]
async fn a_drop_ends_the_run_on_the_refusal_its_row_records() {
    let world = a_limited_world().await;
    stopped_before_the_runs_mark(&world).await;
    let whole = the_whole_response(&world);
    let from = world.sink.events().len();

    world.sink.set_max_payload(16 * 1024 * 1024);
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
        ["llm_response", "failed", "invocation_archived"],
        "what goes out before the drop"
    );
    let copies = copies_in_its_place(&events, &whole, LIMIT);
    assert_eq!(copies.len(), 2, "the same event without its parts, again");
    assert_the_run_ended_on_the_refusal(&events, &whole, &copies[1]);
    assert!(
        world
            .store
            .find_in_flight_invocations()
            .await
            .unwrap()
            .is_empty(),
        "the run has ended"
    );
    assert_the_cost_reports_count_the_call_once(&world, &events).await;
}
