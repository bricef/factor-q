//! The dead-letter watch against the dispatcher's records (issue 967).
//!
//! The real watch ([`AdvisoryWatch::handle_advisory`]) is handed the
//! broker's own MAX_DELIVERIES advisory for a real trigger, and consults
//! what the arena's dispatcher left on record: its claim store, the stub
//! worker's WAL, and the copies it is handling. The trigger is published
//! for real and exhausted on a scratch durable of the trigger stream that
//! never acks, with a one-second ack window and two deliveries, so the
//! broker emits its advisory within seconds; the advisory names the
//! message, not the durable that ran out, which is why a scratch durable
//! can stand for the dispatcher's. The dispatcher's own copies are made by
//! the arena, as the tests beside this file make them, so each life's
//! faults are the test's to place: a copy's task dies, a mark is refused,
//! an answer is lost. Every assertion is on a decision: the outcome, the
//! dead-letter event or its absence, the claim and the counts.

use std::time::Duration;

use futures::StreamExt;
use serde_json::json;

use super::{Arena, Run, SEQ, arena, exec, heal, refuse_updates};
use crate::agent::AgentId;
use crate::bus::{ADVISORY_STREAM_NAME, TRIGGER_STREAM_NAME};
use crate::control_plane::advisory_watch::test_kit::{self, PAST};
use crate::control_plane::advisory_watch::{
    AdvisoryOutcome, AdvisoryWatch, CONSUMER_NAME as WATCH_CONSUMER, HELD_VERDICT_MIN_LOOKS,
};
use crate::control_plane::dispatcher::{ClaimMark, Exhausted};
use crate::dead_letter::{
    DEAD_LETTER_SOURCE_KEY, DEAD_LETTER_STREAM_SEQ_KEY, DEAD_LETTER_TRIGGER_ID_KEY, StartUnchecked,
    from_event,
};
use crate::events::{Event, EventPayload, FailureKind, subjects};
use crate::trigger::PublishedTrigger;

mod incarnation;
mod records_first;
mod unreadable;

/// The delivery the tests hand the watch an advisory on: enough looks
/// that only the advisory's age decides whether a verdict is still held.
const LOOKED: u64 = HELD_VERDICT_MIN_LOOKS;

/// Publish the arena's trigger for real: the message the advisory names.
async fn publish(arena: &Arena) -> PublishedTrigger {
    let published = arena
        .bus
        .publish_trigger(
            &AgentId::new(&arena.agent).unwrap(),
            &json!({ "input": "hi" }),
        )
        .await
        .expect("publish the trigger");
    assert_eq!(
        published.stream_seq, SEQ,
        "the arena's copies name the message at this sequence"
    );
    published
}

/// Exhaust the published trigger on a scratch durable that never acks,
/// and return the broker's MAX_DELIVERIES advisory as the watch's stream
/// captured it ([`test_kit::exhaust`]).
async fn exhaust(arena: &Arena) -> Vec<u8> {
    test_kit::exhaust(&arena.bus, &arena.agent).await
}

/// The real watch, consulting the arena's dispatcher.
fn watch(arena: &Arena) -> AdvisoryWatch {
    AdvisoryWatch::new(arena.bus.clone(), &arena.dispatcher)
}

/// The trigger's dead letter, if one was written.
async fn dead_letter(arena: &Arena) -> Option<Event> {
    test_kit::last_failed(&arena.bus, &arena.agent).await
}

/// How many exhausted triggers the watch kept out of the dead letters.
fn kept(arena: &Arena) -> u64 {
    arena
        .bus
        .consumer_ledger()
        .record(WATCH_CONSUMER)
        .started_not_dead_lettered
}

/// How many exhausted triggers the watch kept out of the dead letters
/// because their claim was consumed (issue 1055).
fn kept_as_consumed(arena: &Arena) -> u64 {
    arena
        .bus
        .consumer_ledger()
        .record(WATCH_CONSUMER)
        .consumed_not_dead_lettered
}

/// Deliveries 1 to `n` fail transiently before any start, and are NAKed.
async fn fail(arena: &Arena, n: u32) {
    for delivered in 1..=n {
        arena.worker.queue(Run::FailsTransiently);
        let answered = arena.deliver(delivered, false).await;
        assert_eq!(answered.naks, 1, "delivery {delivered}: {answered:?}");
    }
}

/// The claim, as `(marked started, the invocation it names)`.
async fn claim(arena: &Arena) -> Option<(bool, Option<String>)> {
    arena
        .claim(SEQ)
        .await
        .map(|row| (row.started, row.invocation_id))
}

/// **A last delivery whose run started and whose task then died is not
/// dead-lettered.** Four deliveries fail transiently; the fifth and last
/// starts the run, whose task panics in the poll of its first WAL write,
/// so no answer reaches the broker and no copy follows. The WAL holds the
/// run in flight; the watch finds it, marks the claim, and writes no
/// `trigger_exhausted`.
#[tokio::test]
async fn a_last_delivery_whose_run_started_and_whose_task_died_is_not_dead_lettered() {
    let (arena, _server) = arena().await;
    publish(&arena).await;
    fail(&arena, 4).await;
    arena.worker.queue(Run::DiesAfterStart);
    let last = arena.deliver(5, false).await;
    assert!(last.panicked, "{last:?}");
    let run = arena.worker.starts()[4].0.to_string();
    let advisory = exhaust(&arena).await;

    let outcome = watch(&arena)
        .handle_advisory(&advisory, LOOKED)
        .await
        .unwrap();

    assert_eq!(outcome, AdvisoryOutcome::RunStarted);
    assert!(
        dead_letter(&arena).await.is_none(),
        "a trigger whose run started is not dead-lettered"
    );
    assert_eq!(
        claim(&arena).await,
        Some((true, Some(run))),
        "the watch marked the claim, naming the run"
    );
    assert_eq!(kept(&arena), 1);
}

/// **A last delivery whose mark landed and whose ack was lost is not
/// dead-lettered.** The fifth delivery starts the run, marks the claim and
/// acks, and the ack is lost. The claim records the start.
#[tokio::test]
async fn a_last_delivery_whose_mark_landed_and_whose_ack_was_lost_is_not_dead_lettered() {
    let (arena, _server) = arena().await;
    publish(&arena).await;
    fail(&arena, 4).await;
    let last = arena.deliver(5, true).await;
    assert!(!last.panicked, "{last:?}");
    let run = arena.worker.starts()[4].0.to_string();
    assert_eq!(claim(&arena).await, Some((true, Some(run.clone()))));
    let advisory = exhaust(&arena).await;

    let outcome = watch(&arena)
        .handle_advisory(&advisory, LOOKED)
        .await
        .unwrap();

    assert_eq!(outcome, AdvisoryOutcome::RunStarted);
    assert!(dead_letter(&arena).await.is_none());
    assert_eq!(claim(&arena).await, Some((true, Some(run))));
    assert_eq!(kept(&arena), 1);
}

/// **A last delivery that is a copy of a run started earlier, whose ack
/// was lost, is not dead-lettered.** The fourth delivery starts the run,
/// the claim store refuses its mark and its ack is lost; the fifth is a
/// copy of that run, settled by the record, whose mark is refused too and
/// whose ack is lost as well. The claim is still `claimed`, naming a run
/// the WAL holds finished: the watch marks it, and nothing starts twice.
#[tokio::test]
async fn a_last_delivery_that_copies_a_run_started_earlier_is_not_dead_lettered() {
    let (arena, _server) = arena().await;
    publish(&arena).await;
    fail(&arena, 3).await;
    refuse_updates(&arena.claim_db).await;
    let fourth = arena.deliver(4, true).await;
    assert!(!fourth.panicked, "{fourth:?}");
    let run = arena.worker.starts()[3].0.to_string();
    let fifth = arena.deliver(5, true).await;
    assert!(!fifth.panicked, "{fifth:?}");
    assert_eq!(claim(&arena).await, Some((false, Some(run.clone()))));
    heal(&arena.claim_db).await;
    let advisory = exhaust(&arena).await;

    let outcome = watch(&arena)
        .handle_advisory(&advisory, LOOKED)
        .await
        .unwrap();

    assert_eq!(outcome, AdvisoryOutcome::RunStarted);
    assert!(dead_letter(&arena).await.is_none());
    assert_eq!(
        claim(&arena).await,
        Some((true, Some(run))),
        "the watch marked the claim, naming the run on record"
    );
    assert_eq!(arena.worker.starts().len(), 4, "nothing started twice");
    assert_eq!(kept(&arena), 1);
}

/// **A last delivery whose run was archived while the watch read its
/// records is not dead-lettered.** The fifth delivery's run finishes with
/// its mark refused and its ack lost, so the claim is `claimed` and the WAL
/// holds the run finished. When the watch asks the worker about it, the
/// worker hands the run off to the archive (the ownership row written, then
/// the WAL row deleted) and answers from a WAL that no longer holds it. The
/// ownership row, read second, does: the watch finds the start there,
/// marks the claim, and writes no dead letter. Ignoring the ownership row,
/// or reading it before the WAL, would dead-letter a run that finished.
#[tokio::test]
async fn a_last_delivery_whose_run_was_archived_meanwhile_is_not_dead_lettered() {
    let (arena, _server) = arena().await;
    publish(&arena).await;
    fail(&arena, 4).await;
    refuse_updates(&arena.claim_db).await;
    let last = arena.deliver(5, true).await;
    assert!(!last.panicked, "{last:?}");
    let run = arena.worker.starts()[4].0.to_string();
    heal(&arena.claim_db).await;
    assert_eq!(claim(&arena).await, Some((false, Some(run.clone()))));
    let advisory = exhaust(&arena).await;
    *arena.worker.hands_off_on_read.lock().unwrap() = Some(std::sync::Arc::clone(&arena.claims));

    let outcome = watch(&arena)
        .handle_advisory(&advisory, LOOKED)
        .await
        .unwrap();

    assert_eq!(outcome, AdvisoryOutcome::RunStarted);
    assert!(
        arena.wal().await.is_empty(),
        "the run was handed off while the watch read the WAL"
    );
    assert!(dead_letter(&arena).await.is_none());
    assert_eq!(claim(&arena).await, Some((true, Some(run))));
    assert_eq!(kept(&arena), 1);
}

/// **A trigger with nothing on record is dead-lettered as before.** Four
/// deliveries fail transiently and the fifth's task dies before its first
/// WAL write: the claim is `claimed`, no copy handles it, and nothing of
/// its run is on record. The watch writes the same `trigger_exhausted` it
/// always has, with the same annotations, and leaves the claim alone.
#[tokio::test]
async fn a_trigger_with_nothing_on_record_is_dead_lettered_as_before() {
    let (arena, _server) = arena().await;
    let published = publish(&arena).await;
    fail(&arena, 4).await;
    arena.worker.queue(Run::DiesBeforeStart);
    let last = arena.deliver(5, false).await;
    assert!(last.panicked, "{last:?}");
    let advisory = exhaust(&arena).await;

    let outcome = watch(&arena)
        .handle_advisory(&advisory, LOOKED)
        .await
        .unwrap();

    assert_eq!(outcome, AdvisoryOutcome::Emitted);
    let event = dead_letter(&arena)
        .await
        .expect("the trigger is dead-lettered");
    assert!(
        matches!(&event.payload, EventPayload::Failed(p) if matches!(p.error_kind, FailureKind::TriggerExhausted)),
        "{:?}",
        event.payload
    );
    let annotations = &event.annotations.0;
    assert_eq!(
        annotations.get(DEAD_LETTER_STREAM_SEQ_KEY),
        Some(&json!(SEQ))
    );
    assert_eq!(
        annotations.get(DEAD_LETTER_SOURCE_KEY),
        Some(&json!("advisory"))
    );
    assert_eq!(
        annotations.get(DEAD_LETTER_TRIGGER_ID_KEY),
        Some(&json!(published.id.to_string()))
    );
    assert_eq!(
        claim(&arena).await.map(|(started, _)| started),
        Some(false),
        "the claim is left as it was"
    );
    assert_eq!(kept(&arena), 0);
}

/// **A trigger whose records cannot be read is held, not dead-lettered,
/// until they can.** The fifth delivery's run started and its task died,
/// so a start is on record, but the worker cannot say what its WAL holds.
/// A dead letter written now could be false, so the verdict is held: no
/// event, the claim untouched, and the advisory comes back to be decided
/// again. Once the WAL can be read, the run is found.
#[tokio::test]
async fn a_trigger_whose_records_cannot_be_read_is_held_until_they_can() {
    let (arena, _server) = arena().await;
    publish(&arena).await;
    fail(&arena, 4).await;
    arena.worker.queue(Run::DiesAfterStart);
    arena.deliver(5, false).await;
    let advisory = exhaust(&arena).await;
    arena
        .worker
        .fail_wal_reads
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let watch = watch(&arena);

    let held = watch.handle_advisory(&advisory, LOOKED).await.unwrap();

    assert!(
        matches!(held, AdvisoryOutcome::Held(_)),
        "the verdict is held while the records cannot be read: {held:?}"
    );
    assert!(dead_letter(&arena).await.is_none());
    assert_eq!(claim(&arena).await.map(|(started, _)| started), Some(false));
    arena
        .worker
        .fail_wal_reads
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        watch.handle_advisory(&advisory, LOOKED).await.unwrap(),
        AdvisoryOutcome::RunStarted
    );
    assert!(dead_letter(&arena).await.is_none());
    assert_eq!(claim(&arena).await.map(|(started, _)| started), Some(true));
    assert_eq!(kept(&arena), 1);
}

/// **A trigger whose claim a copy is still handling when its deliveries
/// run out is held until that copy ends, and then not dead-lettered if its
/// run started.** The first copy waits in setup, before its first WAL
/// write, with nothing on record, while the broker spends the trigger's
/// deliveries. Dead-lettering now would be false if the run then starts,
/// so the verdict is held. The run starts and the copy marks its claim;
/// asked again, the watch finds the start.
#[tokio::test]
async fn a_trigger_still_handled_is_held_and_not_dead_lettered_once_its_run_starts() {
    let (arena, _server) = arena().await;
    publish(&arena).await;
    arena.worker.queue(Run::WaitsInSetup);
    let first = arena.spawn_delivery(SEQ, 1, false);
    arena.worker.until_waiting(1).await;
    let advisory = exhaust(&arena).await;
    let watch = watch(&arena);

    let held = watch.handle_advisory(&advisory, LOOKED).await.unwrap();

    assert!(
        matches!(held, AdvisoryOutcome::Held(_)),
        "the verdict is held while a copy handles the claim: {held:?}"
    );
    assert!(dead_letter(&arena).await.is_none());
    arena.worker.setup_gate.add_permits(1);
    let first = arena.finish(first).await;
    assert_eq!(first.acks, 1, "{first:?}");
    assert_eq!(
        watch.handle_advisory(&advisory, LOOKED).await.unwrap(),
        AdvisoryOutcome::RunStarted
    );
    assert!(dead_letter(&arena).await.is_none());
    assert_eq!(kept(&arena), 1);
}

/// **A trigger whose claim a copy is still handling is dead-lettered once
/// that copy ends with nothing on record.** As above, but the first copy's
/// task dies in setup, before its first WAL write: held while it was
/// handled, the verdict is then the dead letter it always was, and the
/// trigger is not lost.
#[tokio::test]
async fn a_trigger_still_handled_is_dead_lettered_once_its_copy_ends_with_nothing_on_record() {
    let (arena, _server) = arena().await;
    publish(&arena).await;
    arena.worker.queue(Run::WaitsInSetupThenDiesBeforeStart);
    let first = arena.spawn_delivery(SEQ, 1, false);
    arena.worker.until_waiting(1).await;
    let advisory = exhaust(&arena).await;
    let watch = watch(&arena);

    let held = watch.handle_advisory(&advisory, LOOKED).await.unwrap();

    assert!(
        matches!(held, AdvisoryOutcome::Held(_)),
        "the verdict is held while a copy handles the claim: {held:?}"
    );
    arena.worker.setup_gate.add_permits(1);
    let first = arena.finish(first).await;
    assert!(first.panicked, "{first:?}");
    assert_eq!(
        watch.handle_advisory(&advisory, LOOKED).await.unwrap(),
        AdvisoryOutcome::Emitted
    );
    assert!(dead_letter(&arena).await.is_some());
    assert_eq!(kept(&arena), 0);
}

/// **An advisory from an earlier incarnation of the trigger stream does not
/// consult today's claims.** The claim table keys on the stream's
/// incarnation, which the advisory does not carry; a sequence the broker
/// reported before the stream was last created names another message, so
/// the claim at that sequence today says nothing about it. Such an advisory
/// is dead-lettered, naming no trigger ([`incarnation`] has what the dead
/// letter says), and the claim is left alone, though here the claim at that
/// sequence has a start on record.
#[tokio::test]
async fn an_advisory_from_an_earlier_incarnation_of_the_stream_does_not_consult_the_claims() {
    let (arena, _server) = arena().await;
    publish(&arena).await;
    fail(&arena, 4).await;
    arena.worker.queue(Run::DiesAfterStart);
    arena.deliver(5, false).await;
    let advisory = exhaust(&arena).await;
    let mut earlier: serde_json::Value = serde_json::from_slice(&advisory).unwrap();
    earlier["timestamp"] = json!("2000-01-01T00:00:00Z");
    let earlier = serde_json::to_vec(&earlier).unwrap();

    let outcome = watch(&arena)
        .handle_advisory(&earlier, LOOKED)
        .await
        .unwrap();

    assert_eq!(outcome, AdvisoryOutcome::Emitted);
    assert_eq!(
        claim(&arena).await.map(|(started, _)| started),
        Some(false),
        "the claim is not consulted, so not marked"
    );
    assert_eq!(kept(&arena), 0);
}

/// The watch's own durable, as the broker reports it.
async fn watch_consumer(arena: &Arena) -> async_nats::jetstream::consumer::Info {
    arena
        .bus
        .jetstream()
        .get_stream(ADVISORY_STREAM_NAME)
        .await
        .expect("the advisory stream")
        .get_consumer::<async_nats::jetstream::consumer::pull::Config>(WATCH_CONSUMER)
        .await
        .expect("the watch's durable")
        .info()
        .await
        .expect("its info")
        .clone()
}

/// Exhaust every published trigger of the arena's agent on one scratch
/// durable that never acks, and wait until the broker's advisories for
/// all `messages` of them are on the watch's stream.
async fn exhaust_all(arena: &Arena, messages: u64) {
    let consumer = arena
        .bus
        .jetstream()
        .get_stream(TRIGGER_STREAM_NAME)
        .await
        .expect("the trigger stream")
        .create_consumer(async_nats::jetstream::consumer::pull::Config {
            durable_name: Some(format!("exhaust-{}", uuid::Uuid::now_v7().simple())),
            ack_policy: async_nats::jetstream::consumer::AckPolicy::Explicit,
            filter_subject: subjects::trigger(&arena.agent),
            max_deliver: 2,
            ack_wait: Duration::from_secs(1),
            ..Default::default()
        })
        .await
        .expect("a scratch durable");
    let mut deliveries = consumer.messages().await.expect("its messages");
    for delivery in 1..=2 * messages {
        let _unacked = tokio::time::timeout(Duration::from_secs(5), deliveries.next())
            .await
            .unwrap_or_else(|_| panic!("delivery {delivery} within 5s"))
            .expect("the durable is open")
            .expect("a delivery");
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let captured = arena
            .bus
            .jetstream()
            .get_stream(ADVISORY_STREAM_NAME)
            .await
            .expect("the advisory stream")
            .info()
            .await
            .expect("its info")
            .state
            .messages;
        if captured >= messages {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{captured} of {messages} advisories within 15s"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The dead letter for the trigger at `seq`, if one was written.
async fn dead_letter_at(arena: &Arena, seq: u64) -> Option<Event> {
    dead_letter(arena)
        .await
        .filter(|event| event.annotations.0.get(DEAD_LETTER_STREAM_SEQ_KEY) == Some(&json!(seq)))
}

/// **The watch's loop holds a verdict until its cause ends, and decides
/// the advisories behind it meanwhile.** This drives the real loop,
/// `AdvisoryWatch::run`, on the watch's own durable, where every other
/// test here calls the decision by hand. Two triggers run out of
/// deliveries. A copy is still handling the first's claim, so its verdict
/// is held: the loop NAKs the advisory, which stays pending on the durable
/// and comes back. The second, with nothing on record, is dead-lettered
/// meanwhile, so a held verdict does not hold up the rest. Once the copy
/// dies before its first WAL write, the held advisory's next delivery
/// dead-letters the first trigger. A loop that acked a held advisory as
/// done would lose that trigger for good.
#[tokio::test]
async fn the_watch_loop_holds_a_verdict_until_its_cause_ends() {
    let (arena, _server) = arena().await;
    publish(&arena).await;
    let second = arena
        .bus
        .publish_trigger(
            &AgentId::new(&arena.agent).unwrap(),
            &json!({ "input": "two" }),
        )
        .await
        .expect("publish the second trigger");
    assert_eq!(second.stream_seq, SEQ + 1);
    arena.worker.queue(Run::WaitsInSetupThenDiesBeforeStart);
    let first = arena.spawn_delivery(SEQ, 1, false);
    arena.worker.until_waiting(1).await;
    exhaust_all(&arena, 2).await;

    let (stop, stopped) = tokio::sync::oneshot::channel();
    let looping = tokio::spawn(watch(&arena).run(stopped));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while dead_letter_at(&arena, second.stream_seq).await.is_none() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the second trigger, with nothing on record, is dead-lettered while the first is held"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let held = watch_consumer(&arena).await;
        if held.num_redelivered >= 1 {
            assert_eq!(
                held.num_ack_pending, 1,
                "the held advisory is pending on the durable, not acked: {held:?}"
            );
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the held advisory was not delivered again within 10s: {held:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        dead_letter_at(&arena, SEQ).await.is_none(),
        "the first trigger is not dead-lettered while its copy handles the claim"
    );

    arena.worker.setup_gate.add_permits(1);
    let first = arena.finish(first).await;
    assert!(first.panicked, "{first:?}");
    // Past the longest NAK delay this advisory can have reached by now.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(70);
    while dead_letter_at(&arena, SEQ).await.is_none() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the held verdict was not taken once its copy ended"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(watch_consumer(&arena).await.num_ack_pending, 0);
    let _ = stop.send(());
    looping
        .await
        .expect("the loop's task")
        .expect("the loop stops cleanly");
}

/// **The watch asks whether a copy is handling the claim before it reads
/// the records.** The order is load-bearing, as it is in the own-claim arm.
/// The first copy waits in setup, so nothing is on record; the watch's read
/// of the records, if it makes one, is held there; the copy then makes its
/// first WAL write and dies in the same poll, and only then does the watch
/// go on. Asked first, the note holds the verdict, and asked again the
/// watch finds the start. Asked after the records, the watch would have
/// read an empty WAL, found no note once the copy died, and dead-lettered a
/// trigger whose run started.
#[tokio::test]
async fn the_watch_asks_whether_a_copy_is_handling_the_claim_before_it_reads_the_records() {
    let (arena, _server) = arena().await;
    publish(&arena).await;
    arena.worker.queue(Run::WaitsInSetupThenDiesAfterStart);
    let first = arena.spawn_delivery(SEQ, 1, false);
    arena.worker.until_waiting(1).await;
    let advisory = exhaust(&arena).await;
    arena
        .worker
        .hold_wal_reads
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let the_watch = std::sync::Arc::new(watch(&arena));

    let asking = {
        let the_watch = std::sync::Arc::clone(&the_watch);
        let advisory = advisory.clone();
        tokio::spawn(async move { the_watch.handle_advisory(&advisory, LOOKED).await.unwrap() })
    };
    // The watch answers at once, or is held reading the records.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !asking.is_finished()
        && arena
            .worker
            .wal_reads_held
            .load(std::sync::atomic::Ordering::SeqCst)
            == 0
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the watch neither answered nor read the records within 10s"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    arena.worker.setup_gate.add_permits(1);
    let first = arena.finish(first).await;
    assert!(
        first.panicked,
        "the copy dies after its first WAL write: {first:?}"
    );
    arena
        .worker
        .hold_wal_reads
        .store(false, std::sync::atomic::Ordering::SeqCst);
    arena.worker.wal_read_gate.add_permits(1);
    let outcome = asking.await.expect("the watch's task");

    assert!(
        dead_letter(&arena).await.is_none(),
        "a trigger whose run started was dead-lettered: {outcome:?}"
    );
    assert!(
        matches!(outcome, AdvisoryOutcome::Held(_)),
        "the copy was handling the claim when the watch asked: {outcome:?}"
    );
    assert_eq!(
        the_watch.handle_advisory(&advisory, LOOKED).await.unwrap(),
        AdvisoryOutcome::RunStarted
    );
}

/// The advisory, stamped at the moment the trigger stream was created
/// ([`test_kit::stamped_at_the_streams_creation`]).
fn stamped_at_the_streams_creation(arena: &Arena, advisory: &[u8]) -> Vec<u8> {
    test_kit::stamped_at_the_streams_creation(&arena.bus, advisory)
}

/// **A verdict held past the limit, with a copy still handling the claim,
/// ends in a dead letter marked as unchecked.** A held verdict must end on
/// purpose: the advisory stream keeps an advisory for a day, and one that
/// ages out while held is gone with no dead letter, no run and no record.
/// Past the limit the watch writes the dead letter anyway, with the
/// trigger's payload and id as always, and says on it that the start could
/// not be checked, why, and which invocation the claim names, since that
/// run may yet start. The claim is left as it is, and the count of
/// triggers kept for a start on record does not move.
#[tokio::test]
async fn a_verdict_held_past_the_limit_with_a_copy_handling_is_dead_lettered_unchecked() {
    let (arena, _server) = arena().await;
    let published = publish(&arena).await;
    arena.worker.queue(Run::WaitsInSetup);
    let first = arena.spawn_delivery(SEQ, 1, false);
    arena.worker.until_waiting(1).await;
    let copy = arena.worker.starts()[0].0.to_string();
    let advisory = stamped_at_the_streams_creation(&arena, &exhaust(&arena).await);

    let outcome = watch(&arena)
        .with_held_verdict_limit(PAST)
        .handle_advisory(&advisory, LOOKED)
        .await
        .unwrap();

    assert_eq!(outcome, AdvisoryOutcome::Unchecked);
    let event = dead_letter(&arena)
        .await
        .expect("the trigger is dead-lettered");
    let dead = from_event(&event).expect("a dead letter");
    assert_eq!(
        dead.start_unchecked,
        Some(StartUnchecked {
            reason: "a copy of the trigger is still handling its claim".to_string(),
            invocation_id: Some(copy.clone()),
        })
    );
    assert_eq!(dead.trigger_payload, json!({ "input": "hi" }));
    assert_eq!(
        event.annotations.0.get(DEAD_LETTER_TRIGGER_ID_KEY),
        Some(&json!(published.id.to_string()))
    );
    assert_eq!(claim(&arena).await, Some((false, Some(copy))));
    assert_eq!(kept(&arena), 0);
    arena.worker.setup_gate.add_permits(1);
    arena.finish(first).await;
}

/// **A verdict held past the limit with the records unreadable ends the
/// same way.** The last delivery's run started and its task died, so a
/// start is on record, but the worker cannot say what its WAL holds. Past
/// the limit the dead letter is written, marked unchecked with the reason
/// and the invocation the claim names: here the run did start, which is
/// exactly why the mark is there.
#[tokio::test]
async fn a_verdict_held_past_the_limit_with_the_records_unreadable_is_dead_lettered_unchecked() {
    let (arena, _server) = arena().await;
    publish(&arena).await;
    fail(&arena, 4).await;
    arena.worker.queue(Run::DiesAfterStart);
    arena.deliver(5, false).await;
    let run = arena.worker.starts()[4].0.to_string();
    let advisory = stamped_at_the_streams_creation(&arena, &exhaust(&arena).await);
    arena
        .worker
        .fail_wal_reads
        .store(true, std::sync::atomic::Ordering::SeqCst);

    let outcome = watch(&arena)
        .with_held_verdict_limit(PAST)
        .handle_advisory(&advisory, LOOKED)
        .await
        .unwrap();

    assert_eq!(outcome, AdvisoryOutcome::Unchecked);
    let dead = from_event(&dead_letter(&arena).await.expect("dead-lettered")).unwrap();
    let unchecked = dead.start_unchecked.expect("marked unchecked");
    assert!(
        unchecked
            .reason
            .starts_with("the worker could not say whether its WAL holds the run"),
        "{unchecked:?}"
    );
    assert_eq!(unchecked.invocation_id, Some(run));
    assert_eq!(dead.trigger_payload, json!({ "input": "hi" }));
}

/// **Inside the limit a verdict is still held.** The same stamped
/// advisory, a few seconds old, against the watch's own hour.
#[tokio::test]
async fn a_verdict_inside_the_limit_is_still_held() {
    let (arena, _server) = arena().await;
    publish(&arena).await;
    arena.worker.queue(Run::WaitsInSetup);
    let first = arena.spawn_delivery(SEQ, 1, false);
    arena.worker.until_waiting(1).await;
    let advisory = stamped_at_the_streams_creation(&arena, &exhaust(&arena).await);

    let outcome = watch(&arena)
        .handle_advisory(&advisory, LOOKED)
        .await
        .unwrap();

    assert!(
        matches!(outcome, AdvisoryOutcome::Held(_)),
        "a few seconds is inside the hour: {outcome:?}"
    );
    assert!(dead_letter(&arena).await.is_none());
    arena.worker.setup_gate.add_permits(1);
    arena.finish(first).await;
}

/// **An advisory with no timestamp is held only for its first looks.** Its
/// age cannot be told, so it could never be said to have run out; held for
/// as long as it lasted, it would wait until it aged out of its stream. It
/// is held on its first and second deliveries, as any advisory is, so a
/// reason that clears in a moment does not become an unchecked dead
/// letter, and dead-lettered unchecked on the third.
#[tokio::test]
async fn an_advisory_with_no_timestamp_is_held_only_for_its_first_looks() {
    let (arena, _server) = arena().await;
    publish(&arena).await;
    arena.worker.queue(Run::WaitsInSetup);
    let first = arena.spawn_delivery(SEQ, 1, false);
    arena.worker.until_waiting(1).await;
    let mut unstamped: serde_json::Value = serde_json::from_slice(&exhaust(&arena).await).unwrap();
    unstamped
        .as_object_mut()
        .expect("an advisory is an object")
        .remove("timestamp");
    let unstamped = serde_json::to_vec(&unstamped).unwrap();
    let watch = watch(&arena);

    for delivered in 1..HELD_VERDICT_MIN_LOOKS {
        let outcome = watch.handle_advisory(&unstamped, delivered).await.unwrap();
        assert!(
            matches!(outcome, AdvisoryOutcome::Held(_)),
            "look {delivered}: {outcome:?}"
        );
        assert!(dead_letter(&arena).await.is_none());
    }
    let outcome = watch
        .handle_advisory(&unstamped, HELD_VERDICT_MIN_LOOKS)
        .await
        .unwrap();

    assert_eq!(outcome, AdvisoryOutcome::Unchecked);
    assert!(
        from_event(&dead_letter(&arena).await.expect("dead-lettered"))
            .unwrap()
            .start_unchecked
            .is_some()
    );
    arena.worker.setup_gate.add_permits(1);
    arena.finish(first).await;
}

/// Start the watch on `advisory` in a task and wait until it is held in its
/// read of the WAL ([`super::Scripted::hold_wal_reads`]): it has read what
/// the WAL holds and not yet acted on it.
async fn held_in_its_wal_read(
    arena: &Arena,
    the_watch: &std::sync::Arc<AdvisoryWatch>,
    advisory: &[u8],
) -> tokio::task::JoinHandle<AdvisoryOutcome> {
    use std::sync::atomic::Ordering;
    arena.worker.hold_wal_reads.store(true, Ordering::SeqCst);
    let asking = {
        let the_watch = std::sync::Arc::clone(the_watch);
        let advisory = advisory.to_vec();
        tokio::spawn(async move { the_watch.handle_advisory(&advisory, LOOKED).await.unwrap() })
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while arena.worker.wal_reads_held.load(Ordering::SeqCst) == 0 {
        assert!(
            !asking.is_finished() && tokio::time::Instant::now() < deadline,
            "the watch did not reach its read of the WAL"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    arena.worker.hold_wal_reads.store(false, Ordering::SeqCst);
    asking
}

/// **A claim marked between the watch's two reads is a start, not a held
/// verdict.** The claim names a run in flight that no copy is handling
/// (its mark was refused and its ack lost). The watch reads the claim,
/// then the WAL, which holds the run; before it reads the claim again, a
/// copy settles the claim by the record and marks it. The claim is no
/// longer `claimed`. Held for that, the verdict would become, past the
/// limit, a dead letter marked unchecked for a run the watch had read and
/// whose claim says it started. The watch reads the claim once more and
/// finds the mark: the run started, and the trigger is not dead-lettered.
/// Inside the limit, so that only the decision after the second read can
/// answer: past it, the last look would find the run in the WAL as well.
#[tokio::test]
async fn a_claim_marked_between_the_watchs_reads_is_a_start_not_a_held_verdict() {
    let (arena, _server) = arena().await;
    publish(&arena).await;
    refuse_updates(&arena.claim_db).await;
    arena.worker.queue(Run::WaitsAfterStart);
    let first = arena.spawn_delivery(SEQ, 1, true);
    arena.worker.until_waiting(1).await;
    let run = arena.worker.starts()[0].0;
    assert!(
        arena.until_let_go(run, Duration::from_secs(15)).await,
        "the first copy lets go once its mark gives up"
    );
    heal(&arena.claim_db).await;
    let run = run.to_string();
    assert_eq!(claim(&arena).await, Some((false, Some(run.clone()))));
    let advisory = exhaust(&arena).await;
    let the_watch = std::sync::Arc::new(watch(&arena));

    let asking = held_in_its_wal_read(&arena, &the_watch, &advisory).await;
    let second = arena.deliver(2, false).await;
    assert_eq!(
        second.acks, 1,
        "the copy settles the claim by the record: {second:?}"
    );
    assert_eq!(claim(&arena).await, Some((true, Some(run.clone()))));
    arena.worker.wal_read_gate.add_permits(1);
    let outcome = asking.await.expect("the watch's task");

    assert_eq!(outcome, AdvisoryOutcome::RunStarted);
    assert!(dead_letter(&arena).await.is_none());
    assert_eq!(kept(&arena), 1);
    arena.worker.run_gate.add_permits(1);
    arena.finish(first).await;
}

/// **A claim taken again between the watch's reads is not judged by the old
/// run's WAL.** The first copy dies before its start, so its WAL is empty.
/// The watch reads that empty WAL for the abandoned id; before it reads the
/// claim again, a copy takes the claim again under a new id and waits in
/// setup. The claim's second read names the new run, which has no WAL row
/// or ownership row yet: judged with the old run's WAL, that is "nothing on
/// record", a dead letter while the new copy is setting up. The watch
/// checks that the claim still names the run whose WAL it read, holds its
/// verdict, and finds the start once the new copy's run has begun.
#[tokio::test]
async fn a_claim_taken_again_between_the_watchs_reads_is_not_judged_by_the_old_runs_wal() {
    let (arena, _server) = arena().await;
    publish(&arena).await;
    arena.worker.queue(Run::DiesBeforeStart);
    let first = arena.deliver(1, false).await;
    assert!(first.panicked, "{first:?}");
    let abandoned = arena.worker.starts()[0].0.to_string();
    assert_eq!(claim(&arena).await, Some((false, Some(abandoned.clone()))));
    let advisory = exhaust(&arena).await;
    let the_watch = std::sync::Arc::new(watch(&arena));

    let asking = held_in_its_wal_read(&arena, &the_watch, &advisory).await;
    arena.worker.queue(Run::WaitsInSetup);
    let second = arena.spawn_delivery(SEQ, 2, false);
    arena.worker.until_waiting(1).await;
    let retaken = arena.worker.starts()[1].0.to_string();
    assert_ne!(retaken, abandoned);
    assert_eq!(claim(&arena).await, Some((false, Some(retaken.clone()))));
    arena.worker.wal_read_gate.add_permits(1);
    let outcome = asking.await.expect("the watch's task");

    assert!(
        dead_letter(&arena).await.is_none(),
        "dead-lettered while a copy that took the claim again is setting up: {outcome:?}"
    );
    assert!(matches!(outcome, AdvisoryOutcome::Held(_)), "{outcome:?}");
    arena.worker.setup_gate.add_permits(1);
    let second = arena.finish(second).await;
    assert_eq!(second.acks, 1, "{second:?}");
    assert_eq!(
        the_watch.handle_advisory(&advisory, LOOKED).await.unwrap(),
        AdvisoryOutcome::RunStarted
    );
    assert!(dead_letter(&arena).await.is_none());
}

/// **At the limit, a start found in the WAL is a start, even while a copy
/// is still handling the claim.** The run made its first WAL write and its
/// task died; a copy is still noted as handling the claim (its thread
/// blocked after the write, say), so every look holds the verdict. Past the
/// limit the watch's last look reads the WAL once for the run the claim
/// names and finds it: the trigger is not dead-lettered, and the claim is
/// marked, a compare-and-set the copy's own later mark does not mind. Only
/// a found start counts: an empty read would not end the hold.
#[tokio::test]
async fn at_the_limit_a_start_found_in_the_wal_wins_over_a_copy_still_handling() {
    let (arena, _server) = arena().await;
    publish(&arena).await;
    arena.worker.queue(Run::DiesAfterStart);
    arena.deliver(1, false).await;
    let run = arena.worker.starts()[0].0.to_string();
    assert_eq!(claim(&arena).await, Some((false, Some(run.clone()))));
    let advisory = stamped_at_the_streams_creation(&arena, &exhaust(&arena).await);
    let still_handling = arena.dispatcher.handling.begin(&run);

    let held = watch(&arena)
        .handle_advisory(&advisory, LOOKED)
        .await
        .unwrap();
    assert!(
        matches!(held, AdvisoryOutcome::Held(_)),
        "inside the limit, a copy still handling holds the verdict: {held:?}"
    );
    let outcome = watch(&arena)
        .with_held_verdict_limit(PAST)
        .handle_advisory(&advisory, LOOKED)
        .await
        .unwrap();

    assert_eq!(outcome, AdvisoryOutcome::RunStarted);
    assert!(dead_letter(&arena).await.is_none());
    assert_eq!(claim(&arena).await, Some((true, Some(run))));
    assert_eq!(kept(&arena), 1);
    drop(still_handling);
}

/// **An advisory is looked at a few times before its dead letter can be
/// written unchecked, however old it is.** Seen for the first time past the
/// limit (the daemon was down for longer), it would otherwise get one look,
/// and a reason that clears in a moment would become an unchecked dead
/// letter. The watch holds it on its first and second deliveries, and only
/// on its third writes the dead letter marked unchecked.
#[tokio::test]
async fn an_advisory_past_the_limit_is_looked_at_three_times_before_an_unchecked_dead_letter() {
    let (arena, _server) = arena().await;
    publish(&arena).await;
    arena.worker.queue(Run::WaitsInSetup);
    let first = arena.spawn_delivery(SEQ, 1, false);
    arena.worker.until_waiting(1).await;
    let advisory = stamped_at_the_streams_creation(&arena, &exhaust(&arena).await);
    let watch = watch(&arena).with_held_verdict_limit(PAST);

    for delivered in 1..HELD_VERDICT_MIN_LOOKS {
        let outcome = watch.handle_advisory(&advisory, delivered).await.unwrap();
        assert!(
            matches!(outcome, AdvisoryOutcome::Held(_)),
            "look {delivered}: {outcome:?}"
        );
        assert!(dead_letter(&arena).await.is_none());
    }
    assert_eq!(
        watch
            .handle_advisory(&advisory, HELD_VERDICT_MIN_LOOKS)
            .await
            .unwrap(),
        AdvisoryOutcome::Unchecked
    );
    assert!(dead_letter(&arena).await.is_some());
    arena.worker.setup_gate.add_permits(1);
    arena.finish(first).await;
}

/// **A claim gone between the watch's reads does not hide the run the
/// watch read.** The run made its first WAL write and its task died, so the
/// WAL holds it and no copy handles the claim. The watch reads the claim,
/// then the WAL, which holds the run; before it reads the claim again, the
/// row is gone (the test deletes it, as a release would). With no row to
/// mark or to name the run, the WAL's answer, already read, is still a
/// start on record: the trigger is not dead-lettered and its verdict is not
/// held.
#[tokio::test]
async fn a_claim_gone_between_the_watchs_reads_does_not_hide_the_run_it_read() {
    let (arena, _server) = arena().await;
    publish(&arena).await;
    arena.worker.queue(Run::DiesAfterStart);
    arena.deliver(1, false).await;
    let run = arena.worker.starts()[0].0.to_string();
    assert_eq!(claim(&arena).await, Some((false, Some(run))));
    let advisory = exhaust(&arena).await;
    let the_watch = std::sync::Arc::new(watch(&arena));

    let asking = held_in_its_wal_read(&arena, &the_watch, &advisory).await;
    exec(&arena.claim_db, &["DELETE FROM trigger_claim"]).await;
    assert_eq!(claim(&arena).await, None);
    arena.worker.wal_read_gate.add_permits(1);
    let outcome = asking.await.expect("the watch's task");

    assert_eq!(outcome, AdvisoryOutcome::RunStarted);
    assert!(dead_letter(&arena).await.is_none());
}

/// **The real loop ends a hold on the broker's third delivery.** A copy is
/// still handling the claim, so every look holds the verdict, and the
/// watch's limit is half a second. The loop hands each delivery's count, as
/// the broker gives it, to the decision: the first look is inside the
/// limit, the second is past it but only the second, and the third writes
/// the dead letter marked unchecked, about three seconds in (one second,
/// then two, of NAK delay). A loop that handed over any other count could
/// hold the verdict on every delivery until the advisory aged out of its
/// stream a day later, with no dead letter: the silent loss the limit ends.
#[tokio::test]
async fn the_watch_loop_ends_a_hold_past_the_limit_on_the_brokers_third_delivery() {
    let (arena, _server) = arena().await;
    publish(&arena).await;
    arena.worker.queue(Run::WaitsInSetup);
    let first = arena.spawn_delivery(SEQ, 1, false);
    arena.worker.until_waiting(1).await;
    exhaust_all(&arena, 1).await;

    let (stop, stopped) = tokio::sync::oneshot::channel();
    let began = tokio::time::Instant::now();
    let looping = tokio::spawn(watch(&arena).with_held_verdict_limit(PAST).run(stopped));
    let deadline = began + Duration::from_secs(20);
    let event = loop {
        if let Some(event) = dead_letter_at(&arena, SEQ).await {
            break event;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no dead letter within 20s: the hold did not end; consumer={:?}",
            watch_consumer(&arena).await
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let elapsed = began.elapsed();

    assert!(
        from_event(&event)
            .expect("a dead letter")
            .start_unchecked
            .is_some(),
        "marked unchecked"
    );
    assert!(
        elapsed >= Duration::from_millis(2500),
        "held on its first two deliveries (one second, then two): {elapsed:?}"
    );
    let _ = stop.send(());
    looping
        .await
        .expect("the loop's task")
        .expect("the loop stops cleanly");
    arena.worker.setup_gate.add_permits(1);
    arena.finish(first).await;
}

/// A trigger whose run started, whose mark was refused and whose ack was
/// lost, and whose run then finished: its claim is `claimed`, its WAL holds
/// the finished run, and the watch's WAL read will play the archive
/// hand-off (the ownership row is written, then the WAL row deleted) and so
/// find the WAL empty. Returns the run's invocation id.
async fn a_finished_run_handed_off_during_the_watchs_wal_read(arena: &Arena) -> String {
    publish(arena).await;
    refuse_updates(&arena.claim_db).await;
    let first = arena.deliver(1, true).await;
    assert!(!first.panicked, "{first:?}");
    let run = arena.worker.starts()[0].0.to_string();
    heal(&arena.claim_db).await;
    assert_eq!(claim(arena).await, Some((false, Some(run.clone()))));
    *arena.worker.hands_off_on_read.lock().unwrap() = Some(std::sync::Arc::clone(&arena.claims));
    run
}

/// **A claim marked between the watch's reads after its run left the WAL
/// is a start.** The run finished and is handed off to the control plane
/// while the watch reads the WAL, so the watch reads an empty WAL; a copy
/// then settles the claim by the ownership row and marks it, before the
/// watch reads the claim again. The claim is no longer `claimed`, and the
/// watch read no run in the WAL: only its read of the claim once more can
/// call this a start, and it does. Inside the limit, where without that
/// read the verdict would be held.
#[tokio::test]
async fn a_claim_marked_between_the_reads_after_its_run_left_the_wal_is_a_start() {
    let (arena, _server) = arena().await;
    let run = a_finished_run_handed_off_during_the_watchs_wal_read(&arena).await;
    let advisory = exhaust(&arena).await;
    let the_watch = std::sync::Arc::new(watch(&arena));

    let asking = held_in_its_wal_read(&arena, &the_watch, &advisory).await;
    assert!(arena.wal().await.is_empty(), "handed off during the read");
    let second = arena.deliver(2, false).await;
    assert_eq!(
        second.acks, 1,
        "the copy settles by the ownership row: {second:?}"
    );
    assert_eq!(claim(&arena).await, Some((true, Some(run))));
    arena.worker.wal_read_gate.add_permits(1);
    let outcome = asking.await.expect("the watch's task");

    assert_eq!(outcome, AdvisoryOutcome::RunStarted);
    assert!(dead_letter(&arena).await.is_none());
}

/// **The same past the limit is not an unchecked dead letter.** Without
/// the read of the claim once more, the last look would read the run's
/// WAL again, find it empty, and write a dead letter marked unchecked for
/// a trigger whose claim says its run started.
#[tokio::test]
async fn past_the_limit_a_claim_marked_after_its_run_left_the_wal_is_not_dead_lettered() {
    let (arena, _server) = arena().await;
    let run = a_finished_run_handed_off_during_the_watchs_wal_read(&arena).await;
    let advisory = stamped_at_the_streams_creation(&arena, &exhaust(&arena).await);
    let the_watch = std::sync::Arc::new(watch(&arena).with_held_verdict_limit(PAST));

    let asking = held_in_its_wal_read(&arena, &the_watch, &advisory).await;
    assert!(arena.wal().await.is_empty(), "handed off during the read");
    let second = arena.deliver(2, false).await;
    assert_eq!(
        second.acks, 1,
        "the copy settles by the ownership row: {second:?}"
    );
    assert_eq!(claim(&arena).await, Some((true, Some(run))));
    arena.worker.wal_read_gate.add_permits(1);
    let outcome = asking.await.expect("the watch's task");

    assert_eq!(outcome, AdvisoryOutcome::RunStarted);
    assert!(dead_letter(&arena).await.is_none());
}

/// **After a re-take, an unchecked dead letter names the run the claim
/// names now.** Past the limit, the claim names a run whose copy died
/// before its first WAL write. The watch reads the claim, then that run's
/// empty WAL; meanwhile a copy takes the claim again under a new id and
/// waits in setup, so the claim changed and the verdict cannot be taken.
/// The dead letter is written unchecked, and the run it names is the one
/// that may yet start: the re-taken one, which an operator checking it
/// finds. Naming the abandoned run instead, the check would say "never
/// started" while the re-taken run went on to start, and a requeue would
/// run the work twice.
#[tokio::test]
async fn after_a_retake_an_unchecked_dead_letter_names_the_run_the_claim_names_now() {
    let (arena, _server) = arena().await;
    publish(&arena).await;
    arena.worker.queue(Run::DiesBeforeStart);
    let first = arena.deliver(1, false).await;
    assert!(first.panicked, "{first:?}");
    let abandoned = arena.worker.starts()[0].0.to_string();
    let advisory = stamped_at_the_streams_creation(&arena, &exhaust(&arena).await);
    let the_watch = std::sync::Arc::new(watch(&arena).with_held_verdict_limit(PAST));

    let asking = held_in_its_wal_read(&arena, &the_watch, &advisory).await;
    arena.worker.queue(Run::WaitsInSetup);
    let second = arena.spawn_delivery(SEQ, 2, false);
    arena.worker.until_waiting(1).await;
    let retaken = arena.worker.starts()[1].0.to_string();
    assert_ne!(retaken, abandoned);
    arena.worker.wal_read_gate.add_permits(1);
    let outcome = asking.await.expect("the watch's task");

    assert_eq!(outcome, AdvisoryOutcome::Unchecked);
    let unchecked = from_event(&dead_letter(&arena).await.expect("dead-lettered"))
        .expect("a dead letter")
        .start_unchecked
        .expect("marked unchecked");
    assert_eq!(unchecked.invocation_id, Some(retaken.clone()));
    arena.worker.setup_gate.add_permits(1);
    let second = arena.finish(second).await;
    assert_eq!(second.acks, 1, "the re-taken run started: {second:?}");
    assert_eq!(claim(&arena).await, Some((true, Some(retaken))));
}

/// **A run read in the WAL is a start even when the second read of the
/// claim fails.** The run made its first WAL write and its task died. The
/// watch reads the claim, then the WAL, which holds the run; its second
/// read of the claim, joined to the ownership table, errs (the test takes
/// the table away). The start the watch has found is a verdict, not a
/// reason to hold: inside the limit, the trigger is kept out of the dead
/// letters and its claim marked, the mark being on the claim's own table.
#[tokio::test]
async fn a_run_read_in_the_wal_is_a_start_when_the_second_claim_read_fails() {
    let (arena, _server) = arena().await;
    publish(&arena).await;
    arena.worker.queue(Run::DiesAfterStart);
    arena.deliver(1, false).await;
    let run = arena.worker.starts()[0].0.to_string();
    assert_eq!(claim(&arena).await, Some((false, Some(run.clone()))));
    let advisory = exhaust(&arena).await;
    exec(
        &arena.claim_db,
        &["ALTER TABLE coordination_invocation_owner RENAME TO taken_away"],
    )
    .await;

    let outcome = watch(&arena)
        .handle_advisory(&advisory, LOOKED)
        .await
        .unwrap();

    assert_eq!(outcome, AdvisoryOutcome::RunStarted);
    assert!(dead_letter(&arena).await.is_none());
    assert_eq!(claim(&arena).await, Some((true, Some(run))));
}

/// **A trigger consumed without a run is not dead-lettered (issue 1055).**
/// The trigger was dealt with, its claim consumed, and the answer to its
/// delivery never reached the broker, so its deliveries ran out on the
/// broker's side. The watch reads the consumed claim and writes no
/// `trigger_exhausted`: the trigger already has its record. It counts the
/// trigger as kept out of the dead letters as consumed, not as one whose
/// run started.
#[tokio::test]
async fn a_consumed_trigger_is_not_dead_lettered() {
    use crate::control_plane::store::{ClaimState, ConsumedWhy};
    let (arena, _server) = arena().await;
    publish(&arena).await;
    consume_as(&arena, "inv-consumed", ConsumedWhy::FailedForGood).await;
    let advisory = exhaust(&arena).await;

    let outcome = watch(&arena)
        .handle_advisory(&advisory, LOOKED)
        .await
        .unwrap();

    assert_eq!(outcome, AdvisoryOutcome::Consumed);
    assert!(
        dead_letter(&arena).await.is_none(),
        "a consumed trigger must not be dead-lettered"
    );
    assert_eq!(
        kept(&arena),
        0,
        "not counted as a trigger whose run started"
    );
    assert_eq!(
        kept_as_consumed(&arena),
        1,
        "counted as kept out as consumed"
    );
    let row = arena.claims.trigger_claim(consumed_key(&arena)).await;
    assert_eq!(
        row.unwrap().map(|row| (row.state, row.invocation_id)),
        Some((
            ClaimState::Consumed {
                why: ConsumedWhy::FailedForGood
            },
            Some("inv-consumed".to_string())
        )),
        "the claim is left as it was"
    );
}

/// **A trigger dead-lettered on its last delivery is consumed as
/// dead-lettered, and a crash between that write and the ack leaves no
/// second dead letter (issue 1055).** Its last delivery fails transiently;
/// the dispatcher publishes its dead letter, records the claim consumed,
/// and acks. The ack is lost here, as a daemon stopping between the write
/// and the ack would lose it, so the broker's deliveries run out and it
/// raises its advisory. The watch reads the claim first, and the claim
/// says the trigger was dead-lettered: it is answered as a dead letter
/// already written, with no second one, and counted in neither count,
/// since the watch withheld none. A copy that comes anyway, by a replay of
/// the stream, meets the consumed claim and is dropped.
#[tokio::test]
async fn a_dead_lettered_trigger_is_consumed_and_its_lost_ack_writes_no_second_dead_letter() {
    use crate::control_plane::store::{ClaimState, ConsumedWhy};
    let (arena, _server) = arena().await;
    publish(&arena).await;
    fail(&arena, 4).await;
    arena.worker.queue(Run::FailsTransiently);
    let last = arena.deliver(5, true).await;
    assert_eq!((last.acks, last.naks), (0, 0), "the ack is lost: {last:?}");
    let own = dead_letter(&arena)
        .await
        .expect("the dispatcher's own dead letter");
    let run = arena.worker.starts()[4].0.to_string();
    let row = arena.claims.trigger_claim(consumed_key(&arena)).await;
    assert_eq!(
        row.unwrap().map(|row| (row.state, row.invocation_id)),
        Some((
            ClaimState::Consumed {
                why: ConsumedWhy::DeadLettered
            },
            Some(run)
        )),
        "consumed by the last delivery's run, as dead-lettered"
    );
    let advisory = exhaust(&arena).await;

    let outcome = watch(&arena)
        .handle_advisory(&advisory, LOOKED)
        .await
        .unwrap();

    assert_eq!(outcome, AdvisoryOutcome::AlreadySurfaced);
    assert_eq!(
        dead_letter(&arena)
            .await
            .map(|event| event.envelope.event_id),
        Some(own.envelope.event_id),
        "no second dead letter"
    );
    assert_eq!(
        (kept(&arena), kept_as_consumed(&arena)),
        (0, 0),
        "answered as already written, so counted in neither"
    );
    let replayed = arena.deliver(1, false).await;
    assert_eq!((replayed.acks, replayed.naks), (1, 0), "{replayed:?}");
    assert_eq!(arena.worker.starts().len(), 5, "nothing runs again");
}

/// **Past the watch's limit, a claim consumed as dead-lettered whose run
/// cannot be looked up is answered as already surfaced too (issue 1055).**
/// The claim's word cannot be checked, but a dead letter is written either
/// way, the dispatcher's own, so none is due and none was withheld: it is
/// counted in neither count, and its claim is left as it is. Within the
/// limit it is held, as any consumed claim that cannot be checked is.
#[tokio::test]
async fn past_the_limit_an_unverified_claim_consumed_as_dead_lettered_is_already_surfaced() {
    use crate::control_plane::store::{ClaimState, ConsumedWhy};
    let (arena, _server) = arena().await;
    publish(&arena).await;
    consume(&arena, "inv-consumed").await;
    let advisory = stamped_at_the_streams_creation(&arena, &exhaust(&arena).await);
    arena
        .worker
        .fail_wal_reads
        .store(true, std::sync::atomic::Ordering::SeqCst);

    let outcome = watch(&arena)
        .with_held_verdict_limit(PAST)
        .handle_advisory(&advisory, LOOKED)
        .await
        .unwrap();

    assert_eq!(outcome, AdvisoryOutcome::AlreadySurfaced);
    assert!(
        dead_letter(&arena).await.is_none(),
        "the watch writes none of its own"
    );
    assert_eq!((kept(&arena), kept_as_consumed(&arena)), (0, 0));
    let row = arena.claims.trigger_claim(consumed_key(&arena)).await;
    assert_eq!(
        row.unwrap().map(|row| row.state),
        Some(ClaimState::Consumed {
            why: ConsumedWhy::DeadLettered
        }),
        "the claim is left as it was"
    );
}

/// **The claim the dispatcher consumed is read first, and its lost ack
/// writes no second dead letter (issue 1055).** As above, the last
/// delivery's ack is lost after the dispatcher published its dead letter
/// and consumed the claim as dead-lettered. The watch reads the claim
/// first, and the claim says the trigger was dead-lettered: a dead letter
/// is already written, so it writes none and counts the trigger in neither
/// count, since it withheld none. It does not look for that dead letter on
/// the log, which these tests' deliveries could not match anyway: they
/// carry a trigger id other than the one `publish` minted. Another failure
/// of the agent, recorded after the dispatcher's dead letter, is what
/// shows that nothing was written after it.
#[tokio::test]
async fn the_claim_the_dispatcher_consumed_is_read_first_and_its_lost_ack_writes_no_second_dead_letter()
 {
    use crate::events::{FailedPayload, FailurePhase, InvocationTotals};
    let (arena, _server) = arena().await;
    publish(&arena).await;
    fail(&arena, 4).await;
    arena.worker.queue(Run::FailsTransiently);
    let last = arena.deliver(5, true).await;
    assert_eq!((last.acks, last.naks), (0, 0), "the ack is lost: {last:?}");
    assert!(
        dead_letter(&arena).await.is_some(),
        "the dispatcher's own dead letter"
    );
    let other = Event::new(
        AgentId::new(&arena.agent).unwrap(),
        uuid::Uuid::now_v7(),
        EventPayload::Failed(FailedPayload {
            error_kind: FailureKind::RuntimeError,
            error_message: "another failure of the agent, in between".to_string(),
            phase: FailurePhase::Setup,
            partial_totals: InvocationTotals::default(),
            detail: None,
        }),
    );
    arena.bus.publish(&other).await.unwrap();
    let advisory = exhaust(&arena).await;

    let outcome = watch(&arena)
        .handle_advisory(&advisory, LOOKED)
        .await
        .unwrap();

    assert_eq!(
        outcome,
        AdvisoryOutcome::AlreadySurfaced,
        "read off the claim"
    );
    assert_eq!(
        dead_letter(&arena)
            .await
            .map(|event| event.envelope.event_id),
        Some(other.envelope.event_id),
        "no second dead letter: the latest failure is still the other one"
    );
    assert_eq!(
        (kept(&arena), kept_as_consumed(&arena)),
        (0, 0),
        "answered as already written, so counted in neither"
    );
}

/// **A trigger the dispatcher dead-lettered, whose run an operator then
/// drops, keeps its reason (issue 1055).** The dispatcher publishes the
/// trigger's dead letter on its last delivery, consumes the claim as
/// dead-lettered and acks; then the drop of that delivery's run goes
/// through the real handler, which writes the run's ownership row and
/// records the drop on the claim. The claim still says dead-lettered, with
/// the drop beside it, and the last look reads it as consumed, not as a
/// start: the dead letter is still the trigger's own, and can be requeued.
#[tokio::test]
async fn a_dead_lettered_trigger_whose_run_is_then_dropped_keeps_its_reason() {
    use crate::control_plane::CoordinationConsumer;
    use crate::control_plane::dispatcher::ConsumedClaim;
    use crate::control_plane::store::{ClaimState, ConsumedWhy};
    use crate::events::InvocationOperatorRecoveredPayload;
    let (arena, _server) = arena().await;
    publish(&arena).await;
    fail(&arena, 4).await;
    arena.worker.queue(Run::FailsTransiently);
    let last = arena.deliver(5, false).await;
    assert_eq!((last.acks, last.naks), (1, 0), "{last:?}");
    let run = arena.worker.starts()[4].0;

    let consumer = CoordinationConsumer::new(arena.bus.clone(), arena.claims.clone());
    let payload = InvocationOperatorRecoveredPayload {
        action: "drop".to_string(),
        final_phase: "failed".to_string(),
        reason: None,
        requested_by: None,
        archive: None,
        totals: None,
    };
    let event = Event::new(
        AgentId::new(&arena.agent).unwrap(),
        run,
        EventPayload::InvocationOperatorRecovered(payload.clone()),
    );
    consumer
        .handle_invocation_operator_recovered(&event, &payload)
        .await
        .expect("the drop's handler");

    let row = arena
        .claims
        .trigger_claim(consumed_key(&arena))
        .await
        .unwrap()
        .expect("the claim");
    assert_eq!(
        (row.state, row.operator_dropped_at.is_some()),
        (
            ClaimState::Consumed {
                why: ConsumedWhy::DeadLettered
            },
            true
        ),
        "the reason is kept, and the drop recorded beside it"
    );
    let check = arena.dispatcher.exhaustion_check().expect("a claim store");
    assert_eq!(
        check.last_look(SEQ).await,
        Exhausted::Consumed(ConsumedClaim::Checked {
            invocation_id: Some(run.to_string()),
            why: ConsumedWhy::DeadLettered,
            operator_dropped: true,
        }),
        "consumed, not a start"
    );
}

/// **A consumed claim whose run has a start on record is a start (issue
/// 1055).** "Consumed" says no run started; the run it names is on the
/// control plane's record, and that is the truth. The watch writes no
/// dead letter, counts the trigger as one whose run started, and marks the
/// claim started for that run.
#[tokio::test]
async fn a_consumed_trigger_whose_run_has_a_start_on_record_is_a_start() {
    use crate::control_plane::OwnerStatus;
    use crate::control_plane::store::ClaimState;
    let (arena, _server) = arena().await;
    publish(&arena).await;
    consume(&arena, "inv-consumed").await;
    arena
        .claims
        .upsert_invocation_ownership("inv-consumed", &arena.claimant, 100, OwnerStatus::Failed)
        .await
        .unwrap();
    let advisory = exhaust(&arena).await;

    let outcome = watch(&arena)
        .handle_advisory(&advisory, LOOKED)
        .await
        .unwrap();

    assert_eq!(outcome, AdvisoryOutcome::RunStarted);
    assert!(
        dead_letter(&arena).await.is_none(),
        "a trigger whose run started must not be dead-lettered"
    );
    assert_eq!(kept(&arena), 1, "counted as a trigger whose run started");
    assert_eq!(kept_as_consumed(&arena), 0, "and not as consumed");
    let row = arena.claims.trigger_claim(consumed_key(&arena)).await;
    assert_eq!(
        row.unwrap().map(|row| (row.state, row.invocation_id)),
        Some((ClaimState::DurablyStarted, Some("inv-consumed".to_string()))),
        "the claim is marked started for the run on record"
    );
}

/// **A consumed claim whose run cannot be looked up holds the verdict
/// (issue 1055).** The worker cannot say what its WAL holds, so the watch
/// cannot tell a trigger dealt with from one whose run started over it: it
/// holds, as it does for a `claimed` row, and decides when the advisory
/// comes back. Nothing is written, and the claim is left.
#[tokio::test]
async fn a_consumed_trigger_whose_run_cannot_be_looked_up_is_held() {
    use crate::control_plane::store::{ClaimState, ConsumedWhy};
    let (arena, _server) = arena().await;
    publish(&arena).await;
    consume(&arena, "inv-consumed").await;
    let advisory = exhaust(&arena).await;
    arena
        .worker
        .fail_wal_reads
        .store(true, std::sync::atomic::Ordering::SeqCst);

    let outcome = watch(&arena)
        .handle_advisory(&advisory, LOOKED)
        .await
        .unwrap();

    assert!(
        matches!(outcome, AdvisoryOutcome::Held(_)),
        "held: {outcome:?}"
    );
    assert!(dead_letter(&arena).await.is_none());
    assert_eq!(
        (kept(&arena), kept_as_consumed(&arena)),
        (0, 0),
        "a held verdict is not counted"
    );
    let row = arena.claims.trigger_claim(consumed_key(&arena)).await;
    assert_eq!(
        row.unwrap().map(|row| row.state),
        Some(ClaimState::Consumed {
            why: ConsumedWhy::DeadLettered
        }),
        "the claim is left as it was"
    );
}

/// **A consumed claim whose run is in the worker's WAL is a start, on the
/// watch's first look (issue 1055).** The likeliest way a consumed claim is
/// wrong: its run made its first WAL write after all, and nothing else
/// records it yet. The first look finds the run in the WAL, writes no dead
/// letter, counts the trigger among those whose run started and marks the
/// claim started for the run.
#[tokio::test]
async fn a_consumed_trigger_whose_run_is_in_the_wal_is_a_start_on_the_first_look() {
    use crate::control_plane::store::ClaimState;
    let (arena, _server) = arena().await;
    publish(&arena).await;
    let run = uuid::Uuid::now_v7();
    consume(&arena, &run.to_string()).await;
    arena
        .worker
        .wal
        .upsert_invocation_state(&super::wal_row(run, false))
        .await
        .unwrap();
    let advisory = exhaust(&arena).await;

    let outcome = watch(&arena)
        .handle_advisory(&advisory, LOOKED)
        .await
        .unwrap();

    assert_eq!(outcome, AdvisoryOutcome::RunStarted);
    assert!(dead_letter(&arena).await.is_none());
    assert_eq!(kept(&arena), 1, "counted as a trigger whose run started");
    let row = arena.claims.trigger_claim(consumed_key(&arena)).await;
    assert_eq!(
        row.unwrap().map(|row| (row.state, row.invocation_id)),
        Some((ClaimState::DurablyStarted, Some(run.to_string()))),
        "the claim is marked started for the run in the WAL"
    );
}

/// **A claim consumed between the watch's two reads is read as consumed
/// (issue 1055).** The watch reads the claim `claimed`, with no copy
/// handling it, then the WAL, which holds nothing; before it reads the
/// claim again, the claim is consumed, as a copy's answer would consume
/// it. The second read finds it consumed: no dead letter, and not a
/// verdict held because the claim changed. Inside the limit, so that only
/// the decision after the second read can answer. Once the dispatcher
/// writes the state, this second read is the one that meets it.
#[tokio::test]
async fn a_claim_consumed_between_the_watchs_reads_is_read_as_consumed() {
    use crate::control_plane::store::ConsumedWhy;
    let (arena, _server) = arena().await;
    publish(&arena).await;
    let key = consumed_key(&arena);
    arena
        .claims
        .claim_trigger(key, &arena.claimant, "inv-between", 0)
        .await
        .unwrap();
    let advisory = exhaust(&arena).await;
    let the_watch = std::sync::Arc::new(watch(&arena));

    let asking = held_in_its_wal_read(&arena, &the_watch, &advisory).await;
    assert!(
        arena
            .claims
            .consume_trigger_claim(key, "inv-between", &ConsumedWhy::FailedForGood)
            .await
            .unwrap()
    );
    arena.worker.wal_read_gate.add_permits(1);
    let outcome = asking.await.expect("the watch's task");

    assert_eq!(outcome, AdvisoryOutcome::Consumed);
    assert!(dead_letter(&arena).await.is_none());
    assert_eq!(kept_as_consumed(&arena), 1);
}

/// **Past the watch's limit, a consumed claim whose run cannot be looked
/// up is not dead-lettered (issue 1055).** The worker cannot say what its
/// WAL holds, so the claim's word cannot be checked. Either way no dead
/// letter is due: a run on record started, and one not on record was
/// dealt with. Held for an hour, a `claimed` row is dead-lettered marked
/// unchecked; a consumed one is not, and its claim is left as it is.
#[tokio::test]
async fn past_the_limit_a_consumed_trigger_whose_run_cannot_be_looked_up_is_not_dead_lettered() {
    use crate::control_plane::store::{ClaimState, ConsumedWhy};
    let (arena, _server) = arena().await;
    publish(&arena).await;
    consume_as(&arena, "inv-consumed", ConsumedWhy::FailedForGood).await;
    let advisory = stamped_at_the_streams_creation(&arena, &exhaust(&arena).await);
    arena
        .worker
        .fail_wal_reads
        .store(true, std::sync::atomic::Ordering::SeqCst);

    let outcome = watch(&arena)
        .with_held_verdict_limit(PAST)
        .handle_advisory(&advisory, LOOKED)
        .await
        .unwrap();

    assert_eq!(outcome, AdvisoryOutcome::ConsumedUnchecked);
    assert!(
        dead_letter(&arena).await.is_none(),
        "a consumed trigger must not be dead-lettered, checked or not"
    );
    assert_eq!(
        (kept(&arena), kept_as_consumed(&arena)),
        (0, 1),
        "counted as kept out as consumed, unchecked as it is"
    );
    let row = arena.claims.trigger_claim(consumed_key(&arena)).await;
    assert_eq!(
        row.unwrap().map(|row| row.state),
        Some(ClaimState::Consumed {
            why: ConsumedWhy::FailedForGood
        }),
        "the claim is left as it was"
    );
}

/// Every reason a claim can be consumed for but `dead_lettered`, with one a
/// newer build may write that this build does not know.
fn every_reason_but_dead_lettered() -> Vec<crate::control_plane::store::ConsumedWhy> {
    use crate::control_plane::store::ConsumedWhy;
    vec![
        ConsumedWhy::RefusedSubject,
        ConsumedWhy::InvalidAgentId,
        ConsumedWhy::UnknownAgent,
        ConsumedWhy::InvalidPayload,
        ConsumedWhy::RequeuedFromHold,
        ConsumedWhy::AgentRemoved,
        ConsumedWhy::FailedForGood,
        ConsumedWhy::HaltedInSetup,
        ConsumedWhy::ReturnedUnstarted,
        ConsumedWhy::Other("a_reason_from_a_newer_build".to_string()),
    ]
}

/// **A claim consumed for any reason but `dead_lettered` is answered as
/// consumed and counted once, checked or, past the limit, not (issue
/// 1055).** Only a claim consumed as `dead_lettered` records a dead letter
/// already written, the dispatcher's own. For every other reason, one a
/// newer build writes included, the watch withholds the dead letter: it
/// writes none, answers consumed (or, with the run's records unread past
/// its limit, consumed unchecked), and counts the trigger as kept out as
/// consumed, once.
#[tokio::test]
async fn a_claim_consumed_for_any_other_reason_is_answered_as_consumed_and_counted_once() {
    for why in every_reason_but_dead_lettered() {
        for checked in [true, false] {
            let (arena, _server) = arena().await;
            publish(&arena).await;
            consume_as(&arena, "inv-consumed", why.clone()).await;
            let (watcher, advisory, answer) = if checked {
                (
                    watch(&arena),
                    exhaust(&arena).await,
                    AdvisoryOutcome::Consumed,
                )
            } else {
                arena
                    .worker
                    .fail_wal_reads
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                (
                    watch(&arena).with_held_verdict_limit(PAST),
                    stamped_at_the_streams_creation(&arena, &exhaust(&arena).await),
                    AdvisoryOutcome::ConsumedUnchecked,
                )
            };

            let outcome = watcher.handle_advisory(&advisory, LOOKED).await.unwrap();

            let case = format!("consumed as {why}, checked: {checked}");
            assert_eq!(outcome, answer, "{case}");
            assert!(dead_letter(&arena).await.is_none(), "{case}");
            assert_eq!(
                (kept(&arena), kept_as_consumed(&arena)),
                (0, 1),
                "{case}: counted once, as kept out as consumed"
            );
        }
    }
}

/// **Past the watch's limit, a consumed claim whose run's ownership row
/// cannot be read is not dead-lettered either (issue 1055).** The WAL holds
/// nothing for the run; the ownership table cannot be read.
#[tokio::test]
async fn past_the_limit_a_consumed_trigger_whose_ownership_row_cannot_be_read_is_not_dead_lettered()
{
    let (arena, _server) = arena().await;
    publish(&arena).await;
    let why = crate::control_plane::store::ConsumedWhy::FailedForGood;
    consume_as(&arena, "inv-consumed", why).await;
    let advisory = stamped_at_the_streams_creation(&arena, &exhaust(&arena).await);
    exec(
        &arena.claim_db,
        &["ALTER TABLE coordination_invocation_owner RENAME TO owner_out_of_reach"],
    )
    .await;

    let outcome = watch(&arena)
        .with_held_verdict_limit(PAST)
        .handle_advisory(&advisory, LOOKED)
        .await
        .unwrap();

    assert_eq!(outcome, AdvisoryOutcome::ConsumedUnchecked);
    assert!(dead_letter(&arena).await.is_none());
    assert_eq!(kept_as_consumed(&arena), 1);
}

/// **A consumed claim whose run is in the WAL is a start though its
/// ownership row cannot be read (issue 1055).** A start found is never
/// held, as for a `claimed` row: the WAL alone is a start on record. The
/// first look writes no dead letter and marks the claim started for the
/// run, whatever the ownership table could not say.
#[tokio::test]
async fn a_consumed_trigger_whose_run_is_in_the_wal_is_a_start_though_its_ownership_row_cannot_be_read()
 {
    use crate::control_plane::store::ClaimState;
    let (arena, _server) = arena().await;
    publish(&arena).await;
    let run = uuid::Uuid::now_v7();
    consume(&arena, &run.to_string()).await;
    arena
        .worker
        .wal
        .upsert_invocation_state(&super::wal_row(run, false))
        .await
        .unwrap();
    exec(
        &arena.claim_db,
        &["ALTER TABLE coordination_invocation_owner RENAME TO owner_out_of_reach"],
    )
    .await;
    let advisory = exhaust(&arena).await;

    let outcome = watch(&arena)
        .handle_advisory(&advisory, LOOKED)
        .await
        .unwrap();

    assert_eq!(outcome, AdvisoryOutcome::RunStarted);
    assert!(dead_letter(&arena).await.is_none());
    let row = arena.claims.trigger_claim(consumed_key(&arena)).await;
    assert_eq!(
        row.unwrap().map(|row| (row.state, row.invocation_id)),
        Some((ClaimState::DurablyStarted, Some(run.to_string()))),
        "the claim is marked started for the run in the WAL"
    );
}

/// **A consumed claim whose run's ownership row this build cannot read is
/// a start (issue 1055).** The row is there, so the run reached the
/// ownership table, whatever its status says: a start on record, as it is
/// for a `claimed` row's run, and the claim is marked started for it.
#[tokio::test]
async fn a_consumed_trigger_whose_ownership_row_this_build_cannot_read_is_a_start() {
    use crate::control_plane::OwnerStatus;
    use crate::control_plane::store::ClaimState;
    let (arena, _server) = arena().await;
    publish(&arena).await;
    consume(&arena, "inv-consumed").await;
    arena
        .claims
        .upsert_invocation_ownership("inv-consumed", &arena.claimant, 100, OwnerStatus::Failed)
        .await
        .unwrap();
    assert!(
        arena
            .claims
            .overwrite_owner_status_for_test("inv-consumed", "a_status_from_a_newer_build")
            .await
            .unwrap()
    );
    let advisory = exhaust(&arena).await;

    let outcome = watch(&arena)
        .handle_advisory(&advisory, LOOKED)
        .await
        .unwrap();

    assert_eq!(outcome, AdvisoryOutcome::RunStarted);
    assert!(dead_letter(&arena).await.is_none());
    assert_eq!(kept(&arena), 1, "counted as a trigger whose run started");
    let row = arena.claims.trigger_claim(consumed_key(&arena)).await;
    assert_eq!(
        row.unwrap().map(|row| (row.state, row.invocation_id)),
        Some((ClaimState::DurablyStarted, Some("inv-consumed".to_string()))),
        "the claim is marked started for the run on record"
    );
}

/// Start the check's last look at the arena's trigger in a task, and wait
/// until it is held in its first read of the WAL
/// ([`super::Scripted::hold_wal_reads`]); the WAL reads after it are not
/// held.
async fn held_in_its_last_look(arena: &Arena) -> tokio::task::JoinHandle<Exhausted> {
    use std::sync::atomic::Ordering;
    let check = arena.dispatcher.exhaustion_check().expect("a claim store");
    arena.worker.hold_wal_reads.store(true, Ordering::SeqCst);
    let asking = tokio::spawn(async move { check.last_look(SEQ).await });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while arena.worker.wal_reads_held.load(Ordering::SeqCst) == 0 {
        assert!(
            !asking.is_finished() && tokio::time::Instant::now() < deadline,
            "the last look did not reach its read of the WAL"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    arena.worker.hold_wal_reads.store(false, Ordering::SeqCst);
    asking
}

/// **The last look at a consumed claim it then cannot read says what is
/// true of it (issue 1055).** The claim says consumed and the ownership
/// table is out of reach, so the verdict is held unchecked; meanwhile the
/// run reaches the WAL and the claim table goes out of reach too. The last
/// look finds the run in the WAL, a start, and cannot read the claim to
/// mark it. Startup recovery does not mark a consumed claim, and the mark
/// says so.
#[tokio::test]
async fn the_last_look_at_a_consumed_claim_it_cannot_read_says_recovery_leaves_it() {
    let (arena, _server) = arena().await;
    publish(&arena).await;
    let run = uuid::Uuid::now_v7();
    consume(&arena, &run.to_string()).await;
    exec(
        &arena.claim_db,
        &["ALTER TABLE coordination_invocation_owner RENAME TO owner_out_of_reach"],
    )
    .await;

    let asking = held_in_its_last_look(&arena).await;
    arena
        .worker
        .wal
        .upsert_invocation_state(&super::wal_row(run, false))
        .await
        .unwrap();
    exec(
        &arena.claim_db,
        &["ALTER TABLE trigger_claim RENAME TO claim_out_of_reach"],
    )
    .await;
    arena.worker.wal_read_gate.add_permits(1);
    let verdict = asking.await.expect("the check's task");

    let Exhausted::Started {
        invocation_id,
        mark,
        ..
    } = &verdict
    else {
        panic!("a start: {verdict:?}");
    };
    assert_eq!(*invocation_id, run.to_string());
    let mark = mark.to_string();
    assert!(
        mark.starts_with("not marked: the claim could not be read (")
            && mark.ends_with("); if it still says consumed, startup recovery leaves it so"),
        "{verdict:?}"
    );
}

/// **The last look at a `claimed` claim it then cannot read says what is
/// true of it (issue 1055).** As above for a claim still `claimed`, whose
/// run's WAL read the verdict could not settle. The run is in the WAL, a
/// start; the claim cannot be read to mark it, and this daemon's next
/// start marks a `claimed` claim whose run is on record, which the mark
/// says.
#[tokio::test]
async fn the_last_look_at_a_claimed_claim_it_cannot_read_says_the_next_start_marks_it() {
    let (arena, _server) = arena().await;
    publish(&arena).await;
    let run = uuid::Uuid::now_v7();
    arena
        .claims
        .claim_trigger(consumed_key(&arena), &arena.claimant, &run.to_string(), 0)
        .await
        .unwrap();

    let asking = held_in_its_last_look(&arena).await;
    arena
        .worker
        .wal
        .upsert_invocation_state(&super::wal_row(run, false))
        .await
        .unwrap();
    exec(
        &arena.claim_db,
        &["ALTER TABLE trigger_claim RENAME TO claim_out_of_reach"],
    )
    .await;
    arena.worker.wal_read_gate.add_permits(1);
    let verdict = asking.await.expect("the check's task");

    let Exhausted::Started {
        invocation_id,
        mark,
        ..
    } = &verdict
    else {
        panic!("a start: {verdict:?}");
    };
    assert_eq!(*invocation_id, run.to_string());
    let mark = mark.to_string();
    assert!(
        mark.starts_with("not marked: the claim could not be read (")
            && mark.ends_with("); if it still says claimed, this daemon's next start marks it"),
        "{verdict:?}"
    );
}

/// **A run read in the WAL is a start though the claim was consumed under
/// another run since (issue 1055).** The claim is `claimed` for a run the
/// check reads in the WAL; before the check reads the claim again, it is
/// taken again under another id and consumed as dead-lettered. The run in
/// the WAL started, so the trigger is not dead-lettered and its dead letter
/// not requeued, as if the claim had been taken again and left `claimed`;
/// the consumed claim, which names another run, is left as it is.
#[tokio::test]
async fn a_run_read_in_the_wal_is_a_start_though_the_claim_was_consumed_under_another_since() {
    use crate::control_plane::store::{ClaimState, ConsumedWhy};
    let (arena, _server) = arena().await;
    let first = uuid::Uuid::now_v7().to_string();
    let verdict = consumed_under_another_during_the_last_look(&arena, &first, true).await;

    assert!(
        matches!(
            &verdict,
            Exhausted::Started { invocation_id, mark: ClaimMark::Changed, .. }
                if *invocation_id == first
        ),
        "a start for the run in the WAL: {verdict:?}"
    );
    let row = arena.claims.trigger_claim(consumed_key(&arena)).await;
    assert_eq!(
        row.unwrap().map(|row| (row.state, row.invocation_id)),
        Some((
            ClaimState::Consumed {
                why: ConsumedWhy::DeadLettered
            },
            Some("inv-second".to_string())
        )),
        "the claim consumed under another run is left as it is"
    );
}

/// **With nothing read in the WAL, a claim consumed under another run
/// between the check's reads is read as consumed (issue 1055).** As above,
/// with the first run not in the WAL: the trigger was dealt with by the
/// copy that consumed it, so the verdict is that copy's, and past the
/// watch's limit no unchecked dead letter is written for it.
#[tokio::test]
async fn with_nothing_in_the_wal_a_claim_consumed_under_another_since_is_read_as_consumed() {
    use crate::control_plane::dispatcher::ConsumedClaim;
    use crate::control_plane::store::ConsumedWhy;
    let (arena, _server) = arena().await;
    let first = uuid::Uuid::now_v7().to_string();
    let verdict = consumed_under_another_during_the_last_look(&arena, &first, false).await;

    assert_eq!(
        verdict,
        Exhausted::Consumed(ConsumedClaim::Checked {
            invocation_id: Some("inv-second".to_string()),
            why: ConsumedWhy::DeadLettered,
            operator_dropped: false,
        })
    );
}

/// The arena's trigger published and claimed for `first`, in the WAL when
/// `in_the_wal`, and the check's last look at it, during whose first read
/// of the WAL the claim is taken again under `inv-second` and consumed as
/// dead-lettered.
async fn consumed_under_another_during_the_last_look(
    arena: &Arena,
    first: &str,
    in_the_wal: bool,
) -> Exhausted {
    use crate::control_plane::store::ConsumedWhy;
    publish(arena).await;
    let key = consumed_key(arena);
    arena
        .claims
        .claim_trigger(key, &arena.claimant, first, 0)
        .await
        .unwrap();
    if in_the_wal {
        arena
            .worker
            .wal
            .upsert_invocation_state(&super::wal_row(first.parse().unwrap(), false))
            .await
            .unwrap();
    }
    let asking = held_in_its_last_look(arena).await;
    assert!(
        arena
            .claims
            .retake_trigger_claim(key, &arena.claimant, first, "inv-second", 1)
            .await
            .unwrap()
    );
    assert!(
        arena
            .claims
            .consume_trigger_claim(key, "inv-second", &ConsumedWhy::DeadLettered)
            .await
            .unwrap()
    );
    arena.worker.wal_read_gate.add_permits(1);
    asking.await.expect("the check's task")
}

/// The claim store's key for the arena's trigger.
fn consumed_key(arena: &Arena) -> crate::control_plane::store::TriggerKey<'static> {
    crate::control_plane::store::TriggerKey {
        stream: TRIGGER_STREAM_NAME,
        stream_epoch: arena.bus.trigger_stream_epoch(),
        stream_seq: SEQ,
    }
}

/// The arena's trigger claimed by this daemon under `invocation_id` and
/// consumed as dead-lettered, as the dispatcher's consuming answers will.
async fn consume(arena: &Arena, invocation_id: &str) {
    consume_as(
        arena,
        invocation_id,
        crate::control_plane::store::ConsumedWhy::DeadLettered,
    )
    .await;
}

/// The arena's trigger claimed for `invocation_id` and consumed as `why`.
async fn consume_as(
    arena: &Arena,
    invocation_id: &str,
    why: crate::control_plane::store::ConsumedWhy,
) {
    let key = consumed_key(arena);
    arena
        .claims
        .claim_trigger(key, &arena.claimant, invocation_id, 0)
        .await
        .unwrap();
    assert!(
        arena
            .claims
            .consume_trigger_claim(key, invocation_id, &why)
            .await
            .unwrap()
    );
}
