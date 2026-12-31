use crossbeam_utils::CachePadded;
use disrupt_rs::{
    Barrier, BlockingWaitStrategy, BusySpin, Polling, ProcessorSettings, Producer, RingBufferFull,
    Sequence, build_multi_producer, build_single_producer,
    wait_strategies::{BusySpinWaiter, WaitOutcome, WaitStrategy, Waiter, WakeupNotifier},
};
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI64, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

#[test]
fn swapping_processor_settings_cannot_exchange_rings() {
    let (mut left, mut a) = build_single_producer(1, || 0, BusySpin).event_poller();
    let (mut right, mut b) = build_single_producer(2, || 1, BusySpin).event_poller();
    std::mem::swap(a.shared(), b.shared());
    let mut producer = a.build();
    producer.publish(|e| *e = 42);
    assert_eq!(left.poll().unwrap().next(), Some((0, &42)));
    assert_eq!(right.poll().err(), Some(Polling::NoEvents));
}

#[test]
fn a_waiter_cannot_manufacture_or_skip_events() {
    struct Suggest(Sequence);
    impl Waiter for Suggest {
        fn wait_for(
            &mut self,
            _: Sequence,
            _: &impl Barrier,
            _: &CachePadded<AtomicI64>,
        ) -> WaitOutcome {
            WaitOutcome::Available { upper: self.0 }
        }
    }

    let (mut poller, builder) = build_single_producer(2, || 0, BusySpin).event_poller();
    let mut producer = builder.build();
    let mut ahead = Suggest(Sequence::MAX);
    assert_eq!(poller.poll_wait(&mut ahead).err(), Some(Polling::NoEvents));
    producer.publish(|e| *e = 7);
    producer.publish(|e| *e = 8);
    assert_eq!(poller.poll_wait(&mut Suggest(0)).unwrap().len(), 1);
    assert_eq!(
        poller.poll_wait(&mut Suggest(-1)).err(),
        Some(Polling::NoEvents)
    );
    let mut batch = poller.poll_wait(&mut ahead).unwrap();
    assert_eq!(batch.len(), 1);
    assert_eq!(batch.next(), Some((1, &8)));
    drop(batch);
    assert_eq!(producer.try_publish(|_| {}), Ok(2));
}

#[test]
fn stale_waiter_queries_cannot_erase_a_publication_or_bridge_a_gap() {
    struct Probe;
    impl Waiter for Probe {
        fn wait_for(
            &mut self,
            requested: Sequence,
            barrier: &impl Barrier,
            _: &CachePadded<AtomicI64>,
        ) -> WaitOutcome {
            // Both an obsolete start and a reversed limit can alias slot 66.
            barrier.get_after_up_to(1, 1);
            barrier.get_after_up_to(requested, requested + 1 - 64);
            WaitOutcome::Available {
                upper: Sequence::MAX,
            }
        }
    }

    let (mut reader, builder) = build_multi_producer(64, || 0, BusySpin).event_poller();
    let mut first = builder.build();
    let mut later = first.clone();
    first.batch_publish(64, |_| {});
    drop(reader.poll_take(1).unwrap());
    drop(reader.poll().unwrap());

    // Slot 1 still marks the old suffix, but slot 2 now starts a new claim.
    first.batch_publish(2, |_| {});
    first.publish(|v| *v = 66);
    assert_eq!(
        reader.poll_wait(&mut Probe).unwrap().iter().last(),
        Some((66, &66))
    );
    first.publish(|v| {
        later.publish(|next| *next = 68);
        later.batch_publish(2, |slots| {
            for (slot, value) in slots.zip(69..) {
                *slot = value;
            }
        });
        assert_eq!(reader.poll_wait(&mut Probe).err(), Some(Polling::NoEvents));
        *v = 67;
    });
    assert!(reader.poll().unwrap().iter().map(|(_, &v)| v).eq(67..=70));
}

#[test]
fn limited_reads_resume_across_wraps_and_stop_at_the_first_gap() {
    let (mut poller, builder) = build_multi_producer(128, || 0, BusySpin).event_poller();
    let mut first = builder.build();
    let mut later = first.clone();
    first.batch_publish(64, |slots| {
        for (slot, value) in slots.zip(0..) {
            *slot = value;
        }
    });
    // Keep one claim in flight while a second writer publishes past it.
    let mut next = 64;
    for n in [64, 127, 128, 66, 128] {
        first.publish(|slot| {
            later.batch_publish(n - 1, |slots| {
                for (slot, value) in slots.zip(next + 1..) {
                    *slot = value;
                }
            });
            if next == 64 {
                // The last requested slot is still held by the first writer.
                let mut prefix = poller.poll_take(65).unwrap();
                assert_eq!(prefix.len(), 64);
                assert!(prefix.iter().map(|(_, value)| *value).eq(0..64));
            }
            assert_eq!(poller.poll().err(), Some(Polling::NoEvents));
            *slot = next;
        });
        let end = next + n as i64;
        while next < end {
            let mut events = poller.poll_take(63).unwrap();
            let stop = (next + 63).min(end);
            assert!(
                events
                    .iter()
                    .map(|(seq, e)| (seq, *e))
                    .eq((next..stop).map(|i| (i, i)))
            );
            next = stop;
        }
    }
}

#[test]
#[should_panic(expected = "batch_publish(n) requires")]
fn an_impossible_blocking_batch_fails_immediately() {
    let (_, builder) = build_single_producer(2, || 0, BusySpin).event_poller();
    builder.build().batch_publish(3, |_| {});
}

#[test]
fn single_producer_can_retry_a_wrapped_batch_after_an_update_panics() {
    let (mut reader, builder) = build_single_producer(2, || 0, BusySpin).event_poller();
    let mut producer = builder.build();
    producer.publish(|slot| *slot = 1);
    drop(reader.poll().unwrap());

    let failed = catch_unwind(AssertUnwindSafe(|| {
        producer.batch_publish(2, |mut slots| {
            *slots.next().unwrap() = 99;
            panic!("interrupted update");
        });
    }));
    assert!(failed.is_err());
    assert_eq!(reader.poll().err(), Some(Polling::NoEvents));

    assert_eq!(
        producer.try_batch_publish(2, |slots| {
            for (slot, value) in slots.zip([2, 3]) {
                *slot = value;
            }
        }),
        Ok(2)
    );
    drop(producer);
    let mut events = reader.poll().unwrap();
    assert!(events.iter().map(|(seq, &v)| (seq, v)).eq([(1, 2), (2, 3)]));
    drop(events);
    assert_eq!(reader.poll().err(), Some(Polling::Shutdown));
}

#[test]
fn failed_claims_close_the_ring_at_the_earliest_hole() {
    let (mut poller, builder) = build_multi_producer(64, || 0, BusySpin).event_poller();
    let mut first = builder.build();
    let mut later = first.clone();
    first.publish(|slot| *slot = 1);
    let failed = catch_unwind(AssertUnwindSafe(|| {
        first.batch_publish(2, |mut slots| {
            *slots.next().unwrap() = 2;
            later.publish(|_| panic!("later reservation failed"));
        });
    }));
    assert!(failed.is_err());
    // There is still capacity, but an aborted ring cannot accept another claim.
    let mut ran = false;
    let retry = catch_unwind(AssertUnwindSafe(|| later.publish(|_| ran = true)));
    assert!(retry.is_err());
    assert!(!ran);
    drop(first);
    drop(later);
    let mut events = poller.poll().unwrap();
    assert!(events.iter().map(|(_, e)| *e).eq([1]));
    drop(events);
    assert_eq!(poller.poll().err(), Some(Polling::Shutdown));
}

#[derive(Clone)]
struct ObserveWake(Arc<dyn Fn() + Send + Sync>);

impl WaitStrategy for ObserveWake {
    type Waiter = BusySpinWaiter;
    type Notifier = Self;
    fn new_waiter(&self) -> BusySpinWaiter {
        BusySpinWaiter
    }
    fn notifier(&self) -> Self {
        self.clone()
    }
}

impl WakeupNotifier for ObserveWake {
    fn wake(&self) {
        (self.0)();
    }
}

#[test]
fn only_successful_gate_updates_notify_waiters() {
    let (tx, rx) = mpsc::channel();
    let strategy = ObserveWake(Arc::new(move || tx.send(()).unwrap()));
    let (_builder, [gate]) = build_single_producer(2, || (), strategy).new_gates::<1>();
    gate.set(0);
    assert_eq!(rx.try_recv(), Ok(()));
    assert_eq!(gate.compare_and_set(-1, 1), Err(0));
    assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert_eq!(gate.compare_and_set(0, 1), Ok(0));
    assert_eq!(rx.try_recv(), Ok(()));
}

#[test]
fn failed_wakeup_does_not_reuse_an_unread_slot() {
    let first_wake = AtomicBool::new(true);
    let strategy = ObserveWake(Arc::new(move || {
        assert!(!first_wake.swap(false, Ordering::Relaxed), "wake failed");
    }));
    let (mut poller, builder) = build_single_producer(1, || 0, strategy).event_poller();
    let mut producer = builder.build();
    assert!(catch_unwind(AssertUnwindSafe(|| producer.publish(|e| *e = 42))).is_err());
    assert_eq!(producer.try_publish(|e| *e = 99), Err(RingBufferFull));
    assert_eq!(poller.poll().unwrap().next(), Some((0, &42)));
    assert_eq!(producer.try_publish(|_| {}), Ok(1));
}

#[test]
fn dropping_an_unfinished_builder_releases_workers_and_closes_pollers() {
    let (tx, rx) = mpsc::channel();
    let (mut poller, builder) = build_single_producer(2, || (), BlockingWaitStrategy::default())
        .handle_events_with(move |_: &(), _, _| tx.send(()).unwrap())
        .event_poller();
    drop(builder);
    assert_eq!(poller.poll().err(), Some(Polling::Shutdown));
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
}

#[test]
fn poller_abort_stops_live_writers_and_preserves_already_borrowed_events() {
    let (journal, builder) = build_multi_producer(64, || 0, BusySpin).event_poller();
    let (mut reader, builder) = builder.event_poller();
    let mut producer = builder.build();
    let mut other = producer.clone();
    producer.publish(|e| *e = 42);
    let mut events = reader.poll().unwrap();
    let (_, value) = events.next().unwrap();

    journal.abort();
    journal.abort();
    let mut updated = false;
    assert!(catch_unwind(AssertUnwindSafe(|| other.try_publish(|_| updated = true))).is_err());
    assert!(!updated);
    assert_eq!(*value, 42);
    drop(events);
    assert_eq!(reader.poll().err(), Some(Polling::Shutdown));
}

#[test]
fn handler_failure_interrupts_blocked_publishers_and_dependents() {
    let (tx, rx) = mpsc::channel();
    let worker = thread::spawn(move || {
        let delivered = tx.clone();
        let mut producer = build_single_producer(1, || (), BlockingWaitStrategy::default())
            .handle_events_with(|_: &(), _, _| panic!("consumer failed"))
            .and_then()
            .handle_events_with(move |_: &(), _, _| delivered.send(false).unwrap())
            .build();
        producer.publish(|_| {});
        let blocked = catch_unwind(AssertUnwindSafe(|| producer.publish(|_| {})));
        let joined = catch_unwind(AssertUnwindSafe(|| drop(producer)));
        tx.send(blocked.is_err() && joined.is_err()).unwrap();
    });
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(true));
    worker.join().unwrap();
}

#[test]
fn handler_failure_closes_sibling_pollers_and_unused_capacity() {
    struct WorkerState {
        sibling: disrupt_rs::EventPoller<i32, disrupt_rs::SingleProducerBarrier>,
        observed: mpsc::Sender<Option<Polling>>,
    }
    impl Drop for WorkerState {
        fn drop(&mut self) {
            // Teardown can depend on other participants seeing cancellation.
            let _ = self.observed.send(self.sibling.poll().err());
        }
    }
    let (observed, failure) = mpsc::channel();
    let (sibling, builder) = build_single_producer(4, || 0, BusySpin).event_poller();
    let (mut poller, builder) = builder
        .handle_events_and_state_with(
            |_: &mut WorkerState, _: &i32, _, _| panic!("worker stopped"),
            move || WorkerState { sibling, observed },
        )
        .event_poller();
    let mut producer = builder.build();
    producer.publish(|slot| *slot = 42);
    assert_eq!(
        failure.recv_timeout(Duration::from_secs(5)),
        Ok(Some(Polling::Shutdown))
    );
    assert_eq!(poller.poll().err(), Some(Polling::Shutdown));
    assert_eq!(
        poller.poll_wait(&mut BusySpinWaiter).err(),
        Some(Polling::Shutdown)
    );
    let mut ran = false;
    let publish = catch_unwind(AssertUnwindSafe(|| producer.try_publish(|_| ran = true)));
    assert!(publish.is_err());
    assert!(!ran);
    assert!(catch_unwind(AssertUnwindSafe(|| drop(producer))).is_err());
}
