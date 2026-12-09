//! A provider's error text too long for the broker, measured at its real
//! size by the recording sink's own limit (issue 1202).
//!
//! A provider error carries no usage, so this call's `llm.failure` carries
//! no cost; it is still the call's one outcome on the stream (invariant 3),
//! and what goes out in its place is sized as the broker sizes it.

use super::*;

/// The recording sink's `max_payload` here.
const LIMIT: usize = 64 * 1024;

/// **Red before issue 1202.** The provider answers with an error text
/// twice the broker's limit. The call's `llm.failure` goes out without it,
/// saying how large the whole event was and the limit, and the run ends on
/// the refusal, as before.
#[tokio::test]
async fn a_provider_error_too_long_for_the_broker_goes_out_without_its_text() {
    let (world, _broker) = a_world(Limit::Raised).await;
    world.sink.set_max_payload(LIMIT);
    let llm = FixtureClient::new();
    llm.push_error(crate::llm::LlmError::RequestFailed("x".repeat(2 * LIMIT)));
    let outcome = world.run_with(&llm).await;
    assert!(
        ends_on_the_refusal(&outcome),
        "the refusal ends the run: {outcome:?}"
    );
    let refused = world.sink.refused();
    let [whole] = &refused[..] else {
        panic!("the broker refused one event: {:?}", kinds(&refused));
    };
    let events = world.sink.events();
    let copies = copies_in_its_place(&events, whole, LIMIT as u64);
    let [in_its_place] = &copies[..] else {
        panic!("one copy: {copies:?}");
    };
    assert!(
        wire_size(in_its_place) < LIMIT as u64,
        "what goes out in its place fits"
    );
    assert_eq!(
        kinds(&events),
        [
            "triggered",
            "llm_request",
            "llm_dispatched",
            "llm_failure",
            "failed",
            "invocation_archived",
        ],
        "the run's events"
    );
    let failed = the_refusals_failed(&events, whole, LIMIT as u64, 0.0);
    assert_eq!(
        failed.envelope.parent_event_id,
        Some(in_its_place.envelope.event_id),
        "the failed chains on from what went out in the failure's place"
    );
    assert_valid_trace(&events);
}
