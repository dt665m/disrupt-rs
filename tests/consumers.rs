use disrupt_rs::{
    BlockingWaitStrategy, BusySpin, LiteBlockingWaitStrategy, Polling, ProcessorSettings, Producer,
    RingBufferFull, build_multi_producer, build_single_producer, wait_strategies::WaitStrategy,
};
use std::{cell::Cell, rc::Rc, sync::mpsc, thread, time::Duration};

#[test]
fn parallel_handlers_feed_a_second_ring_with_thread_local_totals() {
    let (output, received) = mpsc::channel();
    let mut downstream = build_single_producer(4, || (None, None), BusySpin)
        .handle_events_with(move |event: &(Option<i64>, Option<i64>), _, _| {
            output.send(*event).unwrap()
        })
        .build();
    let (values, recorded) = mpsc::channel();
    let (totals, accumulated) = mpsc::channel();
    let mut upstream = build_single_producer(4, || 0, BusySpin)
        .handle_events_with(move |value: &i64, _, _| values.send(*value).unwrap())
        .handle_events_and_state_with(
            move |sum: &mut Rc<Cell<i64>>, value: &i64, _, _| {
                sum.set(sum.get() + value);
                totals.send(sum.get()).unwrap();
            },
            || Rc::new(Cell::new(0)),
        )
        .and_then()
        .handle_events_with(move |_: &i64, _, _| {
            downstream.publish(|event| {
                *event = (recorded.try_recv().ok(), accumulated.try_recv().ok());
            });
        })
        .build();

    for i in 1..=10 {
        upstream.publish(|value| *value = i);
    }
    drop(upstream);
    let sums = [1, 3, 6, 10, 15, 21, 28, 36, 45, 55];
    assert!(
        received
            .try_iter()
            .eq((1..=10).zip(sums).map(|(n, sum)| (Some(n), Some(sum))))
    );
}

#[test]
fn processor_settings_apply_to_the_next_handler_only() {
    let builder = build_single_producer(4, || (), BusySpin);
    #[cfg(not(miri))]
    let builder = match core_affinity::get_core_ids().and_then(|mut ids| ids.pop()) {
        Some(core) => builder.pin_at_core(core.id),
        None => builder,
    };
    let (tx, rx) = mpsc::channel();
    let report_name = || {
        let tx = tx.clone();
        move |_: &(), _, _| {
            tx.send(thread::current().name().unwrap().to_owned())
                .unwrap()
        }
    };
    let mut producer = builder
        .thread_name("journal")
        .handle_events_with(report_name())
        .and_then()
        .handle_events_with(report_name())
        .build();
    producer.publish(|_| {});
    drop(producer);
    let names = rx.try_iter().collect::<Vec<_>>();
    assert_eq!(names.len(), 2);
    assert_eq!(names[0], "journal");
    assert_ne!(names[1], names[0]);
}

#[test]
fn guard_releases_its_entire_range_and_limits_propagate_downstream() {
    let (mut first, builder) = build_single_producer(4, || 0, BusySpin).event_poller();
    let (mut limited, builder) = builder.and_then().event_poller();
    let (mut last, builder) = builder.and_then().event_poller();
    let mut producer = builder.build();
    assert_eq!(first.poll().err(), Some(Polling::NoEvents));

    producer.publish(|e| *e = 10);
    producer.publish(|e| *e = 20);
    assert!(first.poll_take(0).unwrap().is_empty());
    let mut guard = first.poll().unwrap();
    assert_eq!(guard.len(), 2);
    let mut events = guard.iter();
    assert_eq!(events.size_hint(), (2, Some(2)));
    assert_eq!(events.next(), Some((0, &10)));
    assert_eq!(events.size_hint(), (1, Some(1)));
    assert_eq!(limited.poll().err(), Some(Polling::NoEvents));
    drop(guard);

    for (seq, value) in [(0, 10), (1, 20)] {
        let mut guard = limited.poll_take(1).unwrap();
        assert_eq!(guard.len(), 1);
        assert_eq!(guard.next(), Some((seq, &value)));
        assert_eq!(last.poll().err(), Some(Polling::NoEvents));
        drop(guard);

        let mut downstream = last.poll().unwrap();
        assert_eq!(downstream.next(), Some((seq, &value)));
        assert!(downstream.is_empty());
    }
    drop(producer);
    assert_eq!(first.poll().err(), Some(Polling::Shutdown));
    assert_eq!(limited.poll().err(), Some(Polling::Shutdown));
    assert_eq!(last.poll().err(), Some(Polling::Shutdown));
}

#[test]
fn mixed_consumers_can_drain_after_the_last_producer_drops() {
    let (tx, rx) = mpsc::channel();
    let (mut first, builder) = build_multi_producer(64, || 0, BusySpin)
        .handle_events_with(move |e: &i64, seq, _| tx.send((seq, *e)).unwrap())
        .event_poller();
    let (mut last, builder) = builder.and_then().event_poller();
    let mut producer = builder.build();
    let mut other = producer.clone();
    producer.publish(|e| *e = 10);
    drop(producer);
    assert_eq!(first.poll().unwrap().next(), Some((0, &10)));
    assert_eq!(first.poll().err(), Some(Polling::NoEvents));

    other.publish(|e| *e = 20);
    drop(other);
    assert_eq!(rx.try_iter().collect::<Vec<_>>(), [(0, 10), (1, 20)]);
    let mut held = first.poll().unwrap();
    assert_eq!(held.next(), Some((1, &20)));
    assert_eq!(last.poll().unwrap().next(), Some((0, &10)));
    assert_eq!(last.poll().err(), Some(Polling::NoEvents));
    drop(held);
    assert_eq!(last.poll().unwrap().next(), Some((1, &20)));
    assert_eq!(first.poll().err(), Some(Polling::Shutdown));
    assert_eq!(last.poll().err(), Some(Polling::Shutdown));
}

#[test]
fn every_cursor_and_external_gate_limits_the_next_stage() {
    let (builder, gates) = build_multi_producer(64, || 0, BusySpin).new_gates::<2>();
    let (mut journal, builder) = builder.event_poller();
    let (mut replica, builder) = builder.event_poller();
    let (mut reader, builder) = builder.and_then_with_dependents(&gates).event_poller();
    let mut producer = builder.build();
    let [flush, ack] = gates;
    for n in 0..4 {
        producer.publish(|e| *e = n);
    }

    flush.set(3);
    ack.set(3);
    drop(journal.poll_take(1).unwrap());
    assert_eq!(reader.poll().err(), Some(Polling::NoEvents));
    drop(replica.poll().unwrap());
    assert_eq!(reader.poll().unwrap().next(), Some((0, &0)));

    flush.set(0);
    ack.set(1);
    drop(journal.poll().unwrap());
    assert_eq!(reader.poll().err(), Some(Polling::NoEvents));
    flush.set(2);
    assert_eq!(reader.poll().unwrap().next(), Some((1, &1)));
    assert_eq!(ack.compare_and_set(0, 3), Err(1));
    assert_eq!(reader.poll().err(), Some(Polling::NoEvents));
    assert_eq!(ack.compare_and_set(1, 3), Ok(1));
    assert_eq!(reader.poll().unwrap().next(), Some((2, &2)));
    flush.set(3);
    assert_eq!(reader.poll().unwrap().next(), Some((3, &3)));
}

#[test]
fn opening_a_gate_does_not_free_a_slot_until_the_reader_finishes() {
    let (builder, gates) = build_single_producer(2, || 0, BusySpin).new_gates::<1>();
    let (mut journal, builder) = builder.event_poller();
    let (mut reader, builder) = builder.and_then_with_dependents(&gates).event_poller();
    let mut producer = builder.build();
    producer.publish(|e| *e = 1);
    producer.publish(|e| *e = 2);
    drop(journal.poll().unwrap());
    assert_eq!(reader.poll().err(), Some(Polling::NoEvents));
    assert_eq!(producer.try_publish(|_| {}), Err(RingBufferFull));

    gates[0].set(0);
    let mut held = reader.poll().unwrap();
    assert_eq!(held.next(), Some((0, &1)));
    assert_eq!(producer.try_publish(|_| {}), Err(RingBufferFull));
    drop(held);
    assert_eq!(producer.try_publish(|e| *e = 3), Ok(2));
    assert_eq!(producer.try_publish(|_| {}), Err(RingBufferFull));
}

#[test]
fn journal_abort_ends_a_pending_drain_without_releasing_uncommitted_events() {
    let strategy = BlockingWaitStrategy::default();
    let mut waiter = strategy.new_waiter();
    let (mut journal, builder) = build_single_producer(4, || 0, strategy).event_poller();
    let (builder, gates) = builder.new_gates::<1>();
    let (tx, delivered) = mpsc::channel();
    let (mut reader, builder) = builder
        .and_then_with_dependents(&gates)
        .handle_events_with(move |e: &i64, _, _| tx.send(*e).unwrap())
        .event_poller();
    let mut producer = builder.build();
    let timeout = Duration::from_secs(5);

    producer.publish(|e| *e = 10);
    drop(journal.poll().unwrap());
    gates[0].set(0);
    assert_eq!(delivered.recv_timeout(timeout), Ok(10));
    assert_eq!(reader.poll().unwrap().next(), Some((0, &10)));

    producer.publish(|e| *e = 20);
    // A failed commit releases the guard but cannot advance the gate.
    drop(journal.poll().unwrap());
    let (done, finished) = mpsc::channel();
    let closer = thread::spawn(move || {
        drop(producer);
        done.send(()).unwrap();
    });
    // The journal has caught up to the normal stop marker. The handler
    // cannot reach it, so abort must override a shutdown already in progress.
    assert_eq!(
        journal.poll_wait(&mut waiter).err(),
        Some(Polling::Shutdown)
    );
    journal.abort();
    assert_eq!(finished.recv_timeout(timeout), Ok(()));
    closer.join().unwrap();
    assert_eq!(delivered.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    assert_eq!(reader.poll().err(), Some(Polling::Shutdown));
    assert_eq!(gates[0].get(), 0);
}

fn check_blocking_delivery(strategy: impl WaitStrategy) {
    let (done, finished) = mpsc::channel();
    let worker = thread::spawn(move || {
        let idle = build_single_producer(4, || (), strategy.clone())
            .handle_events_with(|_: &(), _, _| panic!("unexpected delivery"))
            .build();
        drop(idle);

        let (callbacks, delivered) = mpsc::channel();
        let (builder, gates) = build_single_producer(4, || 0, strategy.clone()).new_gates::<1>();
        let (mut journal, builder) = builder.event_poller();
        let (mut reader, builder) = builder
            .and_then_with_dependents(&gates)
            .handle_events_with(move |e: &i64, seq, _| callbacks.send((seq, *e)).unwrap())
            .and_then()
            .event_poller();
        let mut producer = builder.build();
        let mut waiter = strategy.new_waiter();
        producer.publish(|e| *e = 10);
        producer.publish(|e| *e = 20);
        drop(journal.poll().unwrap());

        for (seq, value) in [(0, 10), (1, 20)] {
            gates[0].set(seq);
            let mut guard = reader.poll_wait(&mut waiter).unwrap();
            assert_eq!(delivered.try_recv(), Ok((seq, value)));
            assert_eq!(guard.next(), Some((seq, &value)));
            assert!(guard.is_empty());
        }
        drop(producer);
        assert_eq!(reader.poll_wait(&mut waiter).err(), Some(Polling::Shutdown));
        assert_eq!(delivered.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        done.send(()).unwrap();
    });

    if finished.recv_timeout(Duration::from_secs(5)) == Err(mpsc::RecvTimeoutError::Timeout) {
        panic!("timed out waiting for gated delivery or shutdown");
    }
    worker.join().unwrap();
}

#[test]
fn blocking_delivers_through_a_live_gate_and_shuts_down() {
    check_blocking_delivery(BlockingWaitStrategy::default());
}

#[test]
fn lite_blocking_delivers_through_a_live_gate_and_shuts_down() {
    check_blocking_delivery(LiteBlockingWaitStrategy::default());
}
