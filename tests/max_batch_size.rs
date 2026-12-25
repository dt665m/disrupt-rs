use disrupt_rs::{
    build_multi_producer, build_single_producer, wait_strategies::WaitStrategy,
    BlockingWaitStrategy, BusySpinWithSpinLoopHint, LiteBlockingWaitStrategy, Polling,
    ProcessorSettings, Producer, Sequence, YieldingWaitStrategy,
};
use std::{
    sync::{
        atomic::{AtomicI64, Ordering},
        mpsc::{channel, Receiver, Sender},
        Arc,
    },
    time::Duration,
};

/// Only reached if something is broken.
const TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Default)]
struct Event {
    value: i64,
}

/// A handler that reports the size of each batch. It holds on to the first event until told to
/// continue, so everything published in the meantime is one backlog.
fn batch_sizes() -> (
    impl FnMut(&Event, Sequence, bool) + Send,
    Sender<()>,
    Receiver<usize>,
) {
    let (go, wait_for_go) = channel();
    let (sizes, result) = channel();
    let mut next = 0;
    let mut size = 0;
    let handler = move |event: &Event, sequence: Sequence, end_of_batch: bool| {
        if sequence == 0 {
            wait_for_go.recv_timeout(TIMEOUT).unwrap();
        }
        assert_eq!(next, sequence);
        assert_eq!(event.value, sequence);
        next += 1;
        size += 1;
        if end_of_batch {
            sizes.send(size).unwrap();
            size = 0;
        }
    };
    (handler, go, result)
}

/// Publishes one event, that starts the first batch, and then a backlog of `n` events. Also shuts
/// down with (most of) the backlog unhandled.
fn publish_backlog(mut producer: impl Producer<Event>, n: i64, go: Sender<()>) {
    for i in 0..=n {
        producer.publish(|e| e.value = i);
    }
    go.send(()).unwrap();
    drop(producer);
}

/// The handler finds the events in at most two steps: those published before it saw the first event,
/// and the rest. Each step may end with a smaller batch, all others are full.
fn check_sizes(sizes: Receiver<usize>, published: usize, max: usize) {
    let sizes: Vec<_> = sizes.iter().collect();
    assert_eq!(published, sizes.iter().sum::<usize>());
    assert!(sizes.iter().all(|&size| size <= max), "{sizes:?}");
    let smaller = sizes.iter().filter(|&&size| size < max).count();
    assert!(smaller <= 2, "{sizes:?}");
}

#[test]
fn no_limit_by_default() {
    let (handler, go, sizes) = batch_sizes();
    let producer = build_single_producer(128, Event::default, YieldingWaitStrategy)
        .handle_events_with(handler)
        .build();
    publish_backlog(producer, 100, go);
    assert!(sizes.iter().count() <= 2);
}

#[test]
fn limits_both_kinds_of_handlers_for_single_and_multi_producer() {
    let (handler, go, sizes) = batch_sizes();
    let producer = build_single_producer(128, Event::default, YieldingWaitStrategy)
        .max_batch_size(8)
        .handle_events_with(handler)
        .build();
    publish_backlog(producer, 100, go);
    check_sizes(sizes, 101, 8);

    let (handler, go, sizes) = batch_sizes();
    let producer = build_multi_producer(128, Event::default, YieldingWaitStrategy)
        .max_batch_size(8)
        .handle_events_with(handler)
        .build();
    publish_backlog(producer, 100, go);
    check_sizes(sizes, 101, 8);

    let (mut handler, go, sizes) = batch_sizes();
    let producer = build_single_producer(128, Event::default, YieldingWaitStrategy)
        .max_batch_size(8)
        .handle_events_and_state_with(
            move |_: &mut (), e: &Event, sequence, end_of_batch| handler(e, sequence, end_of_batch),
            || (),
        )
        .build();
    publish_backlog(producer, 100, go);
    check_sizes(sizes, 101, 8);

    let (mut handler, go, sizes) = batch_sizes();
    let producer = build_multi_producer(128, Event::default, YieldingWaitStrategy)
        .max_batch_size(8)
        .handle_events_and_state_with(
            move |_: &mut (), e: &Event, sequence, end_of_batch| handler(e, sequence, end_of_batch),
            || (),
        )
        .build();
    publish_backlog(producer, 100, go);
    check_sizes(sizes, 101, 8);
}

#[test]
fn limit_applies_to_next_handler_only() {
    let (limited, go_limited, limited_sizes) = batch_sizes();
    let (unlimited, go_unlimited, unlimited_sizes) = batch_sizes();
    let mut producer = build_single_producer(128, Event::default, YieldingWaitStrategy)
        .max_batch_size(8)
        .handle_events_with(limited)
        .handle_events_with(unlimited)
        .build();
    for i in 0..=100 {
        producer.publish(|e| e.value = i);
    }
    go_limited.send(()).unwrap();
    go_unlimited.send(()).unwrap();
    drop(producer);
    check_sizes(limited_sizes, 101, 8);
    assert!(unlimited_sizes.iter().count() <= 2);
}

#[test]
fn event_poller_leaves_the_limit_for_the_next_handler() {
    let (handler, go, sizes) = batch_sizes();
    let (mut poller, builder) = build_single_producer(128, Event::default, YieldingWaitStrategy)
        .max_batch_size(8)
        .event_poller();
    let mut producer = builder.handle_events_with(handler).build();
    for i in 0..=100 {
        producer.publish(|e| e.value = i);
    }
    // The poller isn't limited.
    assert_eq!(101, poller.poll().unwrap().len());
    go.send(()).unwrap();
    drop(producer);
    check_sizes(sizes, 101, 8);
    assert_eq!(Some(Polling::Shutdown), poller.poll().err());
}

#[test]
fn huge_limit_is_no_limit() {
    for max in [129, i64::MAX as usize, usize::MAX] {
        let (handler, go, sizes) = batch_sizes();
        let producer = build_single_producer(128, Event::default, YieldingWaitStrategy)
            .max_batch_size(max)
            .handle_events_with(handler)
            .build();
        publish_backlog(producer, 100, go);
        assert!(sizes.iter().count() <= 2);
    }
}

#[test]
#[should_panic(expected = "max_batch_size must be at least 1")]
fn zero_limit_is_rejected() {
    let _ = build_single_producer(8, Event::default, YieldingWaitStrategy).max_batch_size(0);
}

/// The first stage stops in the middle of its backlog until the last stage has seen everything
/// before the current batch. Without a limit the last stage can't see anything at that point.
fn later_stage_progresses_during_backlog<W: WaitStrategy>(wait_strategy: W) {
    const N: i64 = 256;
    let (seen, last_seen) = channel();
    let flushed = Arc::new(AtomicI64::new(-1));
    let is_flushed = Arc::clone(&flushed);

    let first = move |_: &Event, sequence: Sequence, end_of_batch: bool| {
        if sequence == N / 2 {
            while last_seen
                .recv_timeout(TIMEOUT)
                .expect("Last stage should progress.")
                != N / 2 - 1
            {}
        }
        if end_of_batch {
            flushed.store(sequence, Ordering::Relaxed);
        }
    };
    let last = move |event: &Event, sequence: Sequence, _: bool| {
        assert_eq!(event.value, sequence);
        // `Relaxed` is enough: the barrier orders this after the handling of the released batch.
        assert!(is_flushed.load(Ordering::Relaxed) >= sequence);
        let _ = seen.send(sequence);
    };

    let (builder, [gate]) =
        build_single_producer(N as usize, Event::default, wait_strategy).new_gates::<1>();
    let mut producer = builder
        .max_batch_size(16)
        .handle_events_with(first)
        .and_then_with_dependents(std::slice::from_ref(&gate))
        .max_batch_size(16)
        .handle_events_with(|_: &Event, _, _| {})
        .and_then()
        .handle_events_with(last)
        .build();
    gate.set(N - 1);
    // Made available at once.
    producer.batch_publish(N as usize, |events| {
        for (i, event) in events.enumerate() {
            event.value = i as i64;
        }
    });
    // Shutdown with a backlog.
    drop(producer);
}

#[test]
fn later_stage_progresses_during_backlog_spin() {
    later_stage_progresses_during_backlog(BusySpinWithSpinLoopHint);
}

#[test]
fn later_stage_progresses_during_backlog_yielding() {
    later_stage_progresses_during_backlog(YieldingWaitStrategy);
}

#[test]
fn later_stage_progresses_during_backlog_blocking() {
    later_stage_progresses_during_backlog(BlockingWaitStrategy::default());
}

#[test]
fn later_stage_progresses_during_backlog_lite_blocking() {
    later_stage_progresses_during_backlog(LiteBlockingWaitStrategy::default());
}

#[test]
fn producer_gets_free_slots_during_backlog() {
    const N: usize = 64;
    let (published, is_published) = channel();
    let (result, progressed) = channel();
    let handler = move |_: &Event, sequence: Sequence, _: bool| {
        if sequence == N as i64 / 2 {
            // Don't panic here as the producer would then wait forever.
            result
                .send(is_published.recv_timeout(TIMEOUT).is_ok())
                .unwrap();
        }
    };
    let mut producer = build_multi_producer(N, Event::default, YieldingWaitStrategy)
        .max_batch_size(16)
        .handle_events_with(handler)
        .build();
    // Fill the ring buffer and then publish into the slots freed by the first half of it.
    producer.batch_publish(N, |_| {});
    for _ in 0..N / 2 {
        producer.publish(|_| {});
    }
    let _ = published.send(());
    drop(producer);
    assert!(progressed.recv().unwrap(), "Producer should progress.");
}
