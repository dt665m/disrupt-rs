use disrupt_rs::{
    Barrier, BusySpin, BusySpinWithSpinLoopHint, EventPoller, MissingFreeSlots, Polling, Producer,
    RingBufferFull, Sequence, build_multi_producer, build_single_producer,
};
use std::{sync::mpsc, thread};

#[test]
#[should_panic(expected = "Size must be power of 2.")]
fn rejects_non_power_of_two_capacity() {
    build_single_producer(3, || 0, BusySpin);
}

fn check_capacity(
    producers: &mut [impl Producer<i64>],
    mut poller: EventPoller<i64, impl Barrier>,
) {
    assert_eq!(poller.poll().err(), Some(Polling::NoEvents));

    for n in 0..62 {
        assert_eq!(producers[0].try_publish(|e| *e = n), Ok(n));
    }
    for publisher in producers.iter_mut() {
        let mut empty_batch = None;
        let result = publisher.try_batch_publish(0, |events| empty_batch = Some(events.count()));
        assert_eq!(result, Ok(61));
        assert_eq!(empty_batch, Some(0));
        for (requested, missing) in [(4, 2), (102, 100), (usize::MAX, usize::MAX as u64 - 2)] {
            assert_eq!(
                publisher.try_batch_publish(requested, |_| panic!("rejected batch was run")),
                Err(MissingFreeSlots(missing)),
            );
        }
    }

    let last = producers.last_mut().unwrap();
    assert_eq!(
        last.try_batch_publish(2, |events| {
            for (slot, value) in events.zip(62..) {
                *slot = value;
            }
        }),
        Ok(63),
    );
    let mut guard = poller.poll().unwrap();
    assert!(guard.iter().map(|(_, e)| *e).eq(0..64));
    for publisher in producers.iter_mut() {
        assert_eq!(
            publisher.try_publish(|_| panic!("rejected update was run")),
            Err(RingBufferFull),
        );
    }
    drop(guard);

    for (n, publisher) in (64..).zip(producers.iter_mut()) {
        assert_eq!(publisher.try_publish(|e| *e = n), Ok(n));
    }
    let mut guard = poller.poll().unwrap();
    assert!(
        guard
            .iter()
            .map(|(seq, e)| (seq, *e))
            .eq((64..64 + producers.len() as i64).map(|n| (n, n)))
    );
}

#[test]
fn single_producer_respects_held_slots_across_wraparound() {
    let (poller, builder) = build_single_producer(64, || -1, BusySpin).event_poller();
    check_capacity(&mut [builder.build()], poller);
}

#[test]
fn a_wrapped_batch_stays_private_until_the_update_returns() {
    let (mut reader, builder) = build_single_producer(4, || 0, BusySpin).event_poller();
    let mut producer = builder.build();
    producer.batch_publish(3, |slots| {
        for (slot, value) in slots.zip([10, 20, 30]) {
            *slot = value;
        }
    });
    drop(reader.poll_take(2).unwrap());

    producer.batch_publish(3, |mut slots| {
        let tail = slots.next().unwrap();
        *tail = 40;
        // The old publication is still readable while the new one is in progress.
        let mut old = reader.poll().unwrap();
        assert_eq!(old.len(), 1);
        assert_eq!(old.next(), Some((2, &30)));
        drop(old);

        let head = slots.next().unwrap();
        let second = slots.next().unwrap();
        *head = *tail + 10;
        *second = *head + 10;
        assert_eq!(reader.poll().err(), Some(Polling::NoEvents));
        *tail = 41;
    });

    assert!(
        reader
            .poll()
            .unwrap()
            .iter()
            .eq([(3, &41), (4, &50), (5, &60)])
    );
}

#[test]
fn the_slowest_reader_can_change_between_laps() {
    let (mut first, builder) = build_single_producer(4, || -1, BusySpin).event_poller();
    let (mut second, builder) = builder.event_poller();
    let mut producer = builder.build();
    producer.batch_publish(4, |slots| {
        for (slot, value) in slots.zip(10..) {
            *slot = value;
        }
    });
    drop(first.poll().unwrap());

    let mut held = second.poll_take(2).unwrap();
    let mut iter = held.iter();
    let left = iter.next().unwrap();
    let right = iter.next().unwrap();
    assert_eq!(producer.try_publish(|_| {}), Err(RingBufferFull));
    assert_eq!((left, right), ((0, &10), (1, &11)));
    drop(held);
    assert_eq!(
        producer.try_batch_publish(3, |_| {}),
        Err(MissingFreeSlots(1))
    );
    assert_eq!(producer.try_publish(|slot| *slot = 14), Ok(4));
    assert_eq!(producer.try_publish(|slot| *slot = 15), Ok(5));
    assert_eq!(producer.try_publish(|_| {}), Err(RingBufferFull));

    // The second reader overtakes the first across the wrap.
    assert!(second.poll().unwrap().iter().map(|(_, &v)| v).eq(12..16));
    assert_eq!(
        producer.try_batch_publish(3, |_| {}),
        Err(MissingFreeSlots(1))
    );
    assert_eq!(
        producer.try_batch_publish(2, |slots| {
            for (slot, value) in slots.zip(16..) {
                *slot = value;
            }
        }),
        Ok(7)
    );
    drop(producer);
    assert!(first.poll().unwrap().iter().map(|(_, &v)| v).eq(14..18));
    assert!(second.poll().unwrap().iter().map(|(_, &v)| v).eq(16..18));
}

#[test]
fn cloned_producers_share_capacity_and_claims() {
    let (poller, builder) = build_multi_producer(64, || -1, BusySpin).event_poller();
    let producer = builder.build();
    check_capacity(&mut [producer.clone(), producer], poller);
}

#[test]
fn each_isolated_batch_has_one_end_marker_across_wraparound() {
    let (tx, rx) = mpsc::channel();
    let mut producer = build_single_producer(4, || 0, BusySpin)
        .handle_events_with(move |value: &i64, sequence, end| {
            tx.send((sequence, *value, end)).unwrap();
        })
        .build();
    producer.batch_publish(0, |events| assert_eq!(events.count(), 0));
    // Each full batch forces a boundary on both sides of the singleton.
    for (start, size) in [(7, 4), (11, 1), (12, 4)] {
        producer.batch_publish(size, |mut events| {
            assert_eq!(events.size_hint(), (size, Some(size)));
            *events.next().unwrap() = start;
            assert_eq!(events.len(), size - 1);
            for (slot, value) in events.zip(start + 1..) {
                *slot = value;
            }
        });
    }
    drop(producer);
    assert_eq!(
        rx.try_iter().collect::<Vec<_>>(),
        [
            (0, 7, false),
            (1, 8, false),
            (2, 9, false),
            (3, 10, true),
            (4, 11, true),
            (5, 12, false),
            (6, 13, false),
            (7, 14, false),
            (8, 15, true)
        ]
    );
}

#[test]
fn concurrent_single_and_batch_writers_preserve_each_stream() {
    let (tx, rx) = mpsc::channel();
    let mut batch = build_multi_producer(64, || 0, BusySpinWithSpinLoopHint)
        .handle_events_with(move |value: &i64, _, _| tx.send(*value).unwrap())
        .build();
    let mut single = batch.clone();

    thread::scope(|scope| {
        scope.spawn(move || {
            for start in (0..100).step_by(5) {
                batch.batch_publish(5, |events| {
                    for (slot, value) in events.zip(start..) {
                        *slot = value;
                    }
                });
            }
        });
        scope.spawn(move || {
            for n in 100..200 {
                single.publish(|event| *event = n);
            }
        });
    });

    let (batches, singles): (Vec<_>, Vec<_>) = rx.try_iter().partition(|&value| value < 100);
    assert!(batches.into_iter().eq(0..100));
    assert!(singles.into_iter().eq(100..200));
}

#[test]
fn every_reader_sees_coherent_events_in_sequence_under_contention() {
    const WRITERS: usize = 4;
    // Preserve wraparound and fan-out under Miri without interpreting a million writes.
    const PER_WRITER: usize = if cfg!(miri) { 33 } else { 250_000 };
    const CAPACITY: usize = if cfg!(miri) { 64 } else { 1 << 16 };

    #[derive(Default)]
    struct Record {
        id: usize,
        check: usize,
        text: String,
    }

    let (reports, results) = mpsc::channel();
    let reader = || {
        let reports = reports.clone();
        let mut next = [0; WRITERS];
        let mut count = 0;
        let mut failed = false;
        move |event: &Record, sequence: Sequence, _| {
            // Keep draining after an error so writers cannot stall behind this reader.
            if failed {
                return;
            }
            let writer = event.id / PER_WRITER;
            if sequence != count
                || next.get(writer) != Some(&(event.id % PER_WRITER))
                || event.check != !event.id
                || event.text.parse() != Ok(event.id)
            {
                reports.send(Err((sequence, event.id))).unwrap();
                failed = true;
                return;
            }
            next[writer] += 1;
            count += 1;
            if count == (PER_WRITER * WRITERS) as Sequence {
                reports.send(Ok(next)).unwrap();
            }
        }
    };
    let producer = build_multi_producer(CAPACITY, Record::default, BusySpin)
        .handle_events_with(reader())
        .handle_events_with(reader())
        .handle_events_with(reader())
        .build();

    thread::scope(|scope| {
        for writer in 0..WRITERS {
            let mut handle = producer.clone();
            scope.spawn(move || {
                for id in writer * PER_WRITER..(writer + 1) * PER_WRITER {
                    handle.publish(|event| {
                        event.id = id;
                        event.check = !id;
                        event.text = id.to_string();
                    });
                }
            });
        }
    });
    drop(producer);
    assert_eq!(
        results.try_iter().collect::<Vec<_>>(),
        [Ok([PER_WRITER; WRITERS]); 3]
    );
}
