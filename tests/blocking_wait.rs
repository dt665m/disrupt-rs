//! Behaviour of the blocking wait strategies: no wakeup gets lost.
#![cfg(not(miri))] // Many threads and wall clock limits.

use disrupt_rs::{
    build_multi_producer, build_single_producer,
    wait_strategies::{WaitOutcome, WaitStrategy, Waiter, WakeupNotifier},
    Barrier, BlockingWaitStrategy, LiteBlockingWaitStrategy, Polling, Producer, Sequence,
};
use std::{
    hint,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{
        atomic::{AtomicBool, AtomicI64, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};

const STALL: Duration = Duration::from_secs(20);

/// Runs `test` in its own thread and fails if it does not finish in time.
fn with_watchdog(limit: Duration, test: impl FnOnce() + Send + 'static) {
    let (tx, rx) = mpsc::channel();
    let thread = thread::spawn(move || {
        test();
        let _ = tx.send(());
    });
    match rx.recv_timeout(limit) {
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("stuck: a wakeup was lost"),
        _ => thread.join().unwrap(),
    }
}

macro_rules! for_both {
    ($($name:ident => $test:ident;)*) => {$(
        mod $name {
            use super::*;
            #[test]
            fn blocking() {
                with_watchdog(STALL, || $test(BlockingWaitStrategy::default()));
            }
            #[test]
            fn lite_blocking() {
                with_watchdog(STALL, || $test(LiteBlockingWaitStrategy::default()));
            }
        }
    )*};
}

for_both! {
    publish_races_with_falling_asleep => ping_pong;
    all_kinds_of_dependencies => round_trips;
    shutdown => shutdown_while_sleeping;
    gates => gates_wake_sleepers;
    full_ring => producers_wait_for_free_slots;
    full_ring_many_producers => many_producers_wait_for_free_slots;
    full_ring_minimal_progress => producer_needs_only_its_own_slots;
    full_ring_behind_gate => gate_frees_slots;
    full_ring_clone_dropped => shutdown_after_clone_waited;
    foreign_barrier => foreign_barrier_may_do_anything;
}

fn pseudo_random(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

fn spin_until(sequence: &AtomicI64, at_least: Sequence) {
    let mut spins = 0_u32;
    while sequence.load(Ordering::Acquire) < at_least {
        hint::spin_loop();
        spins += 1;
        if spins > 10_000 {
            thread::yield_now();
        }
    }
}

/// Publish single events right when the only consumer is about to sleep. Nothing but the wakeup of
/// that publish can bring the consumer back.
fn ping_pong<W: WaitStrategy>(strategy: W) {
    let seen = Arc::new(AtomicI64::new(-1));
    let handler_seen = seen.clone();
    let mut producer = build_single_producer(1024, || (), strategy)
        .handle_events_with(move |_: &(), sequence, _| {
            handler_seen.store(sequence, Ordering::Release)
        })
        .build();
    let mut random = 0x9E37_79B9;
    let start = Instant::now();
    let mut next = 0;
    while start.elapsed() < Duration::from_secs(2) {
        for _ in 0..100 {
            for _ in 0..pseudo_random(&mut random) % 30 {
                hint::spin_loop();
            }
            producer.publish(|_| {});
            spin_until(&seen, next);
            next += 1;
        }
    }
}

/// Two producers, two parallel consumers, a gated stage and a poller with its own waiter. Every
/// event has to pass all of them before the next one is published.
fn round_trips<W: WaitStrategy>(strategy: W) {
    let first_stage = Arc::new(AtomicI64::new(-1));
    let builder = build_multi_producer(64, || (), strategy.clone());
    let (builder, [gate]) = builder.new_gates();
    let handler_seen = first_stage.clone();
    let builder = builder
        .handle_events_with(|_: &(), _, _| {})
        .handle_events_with(move |_: &(), sequence, _| {
            handler_seen.store(sequence, Ordering::Release)
        })
        .and_then_with_dependents(std::slice::from_ref(&gate))
        .handle_events_with(|_: &(), _, _| {});
    let (mut poller, builder) = builder.and_then().event_poller();
    let producer = builder.build();
    let mut producers = [producer.clone(), producer];

    let polled = Arc::new(AtomicI64::new(-1));
    let poller_seen = polled.clone();
    let poller_thread = thread::spawn(move || {
        let mut waiter = strategy.new_waiter();
        loop {
            match poller.poll_wait(&mut waiter) {
                Ok(mut events) => {
                    let last = (&mut events).last().unwrap().0;
                    drop(events);
                    poller_seen.store(last, Ordering::Release);
                }
                Err(Polling::Shutdown) => return,
                Err(Polling::NoEvents) => unreachable!("no timeouts"),
            }
        }
    });

    let mut random = 0x1234_5678;
    let start = Instant::now();
    let mut next = 0;
    while start.elapsed() < Duration::from_secs(1) {
        producers[next as usize % 2].publish(|_| {});
        // Open the gate before or after the first stage gets there.
        for _ in 0..pseudo_random(&mut random) % 200 {
            hint::spin_loop();
        }
        if next % 4 < 2 {
            gate.set(next);
        } else {
            gate.compare_and_set(next - 1, next).unwrap();
        }
        spin_until(&polled, next);
        next += 1;
    }
    drop(producers);
    poller_thread.join().unwrap();
}

/// Drop the producer while consumers of all stages and a poller sleep or fall asleep.
fn shutdown_while_sleeping<W: WaitStrategy + Default>(_: W) {
    for round in 0..60 {
        let strategy = W::default();
        let handler = || |_: &(), _: Sequence, _: bool| {};
        let builder = build_single_producer(64, || (), strategy.clone())
            .handle_events_with(handler())
            .handle_events_with(handler())
            .handle_events_with(handler())
            .and_then()
            .handle_events_with(handler())
            .handle_events_with(handler())
            .and_then()
            .handle_events_with(handler());
        let (mut poller, builder) = builder.event_poller();
        let mut producer = builder.build();
        let poller_thread = thread::spawn(move || {
            let mut waiter = strategy.new_waiter();
            while poller.poll_wait(&mut waiter).is_ok() {}
        });
        if round % 2 == 0 {
            producer.publish(|_| {});
        }
        thread::sleep(Duration::from_micros([0, 50, 500, 5000][round % 4]));
        drop(producer);
        poller_thread.join().unwrap();
    }
}

/// The stage behind the gate has nothing but the gate to wake it.
fn gates_wake_sleepers<W: WaitStrategy>(strategy: W) {
    let (tx, rx) = mpsc::channel();
    let (builder, [gate, other_gate]) = build_single_producer(64, || (), strategy).new_gates();
    let mut producer = builder
        .handle_events_with(|_: &(), _, _| {})
        .and_then_with_dependents(&[gate.clone(), other_gate.clone()])
        .handle_events_with(move |_: &(), sequence, _| tx.send(sequence).unwrap())
        .build();
    (0..4).for_each(|_| producer.publish(|_| {}));

    let asleep = || thread::sleep(Duration::from_millis(20));
    asleep();
    other_gate.set(1);
    asleep();
    assert!(rx.try_recv().is_err(), "the other gate is closed");
    gate.clone().set(0);
    assert_eq!(rx.recv(), Ok(0));
    asleep();
    gate.compare_and_set(0, 3).unwrap();
    assert_eq!(rx.recv(), Ok(1));
    asleep();
    assert!(rx.try_recv().is_err(), "the other gate is closed");
    other_gate.compare_and_set(1, 3).unwrap();
    assert_eq!((rx.recv(), rx.recv()), (Ok(2), Ok(3)));
    asleep();
    drop(producer);
}

/// Producer and consumer take turns waiting for each other, with batches up to the capacity.
fn producers_wait_for_free_slots<W: WaitStrategy + Default>(_: W) {
    let mut random = 0x2545_F491;
    for size in [1, 2, 8] {
        let handled = Arc::new(AtomicI64::new(0));
        let handler_handled = handled.clone();
        let mut handler_random = 0x4F6C_DD1D;
        let mut producer = build_single_producer(size, || 0, W::default())
            .handle_events_with(move |event: &i64, sequence, _| {
                assert_eq!(*event, sequence);
                // Sometimes about as long as the producer spins before it goes to sleep.
                if sequence % 8 == 0 {
                    for _ in 0..pseudo_random(&mut handler_random) % 3000 {
                        hint::spin_loop();
                    }
                }
                handler_handled.fetch_add(1, Ordering::Relaxed);
            })
            .build();
        let start = Instant::now();
        let mut next = 0;
        while start.elapsed() < Duration::from_millis(500) {
            for _ in 0..100 {
                let n = 1 + pseudo_random(&mut random) as usize % size;
                producer.batch_publish(n, |events| {
                    for event in events {
                        *event = next;
                        next += 1;
                    }
                });
            }
            producer.publish(|event| *event = next);
            next += 1;
        }
        drop(producer);
        assert_eq!(handled.load(Ordering::Relaxed), next);
    }
}

/// Producers with different batch sizes compete for slots that are freed in small portions.
fn many_producers_wait_for_free_slots<W: WaitStrategy>(strategy: W) {
    let (mut poller, builder) = build_multi_producer(64, || 0, strategy).event_poller();
    let producer = builder.build();
    let threads: Vec<_> = [1, 1, 1, 7, 33, 63, 64]
        .into_iter()
        .map(|n: usize| {
            let mut producer = producer.clone();
            thread::spawn(move || {
                let start = Instant::now();
                let mut published = 0;
                while start.elapsed() < Duration::from_secs(1) {
                    producer.batch_publish(n, |events| events.for_each(|event| *event = n));
                    published += n;
                }
                published
            })
        })
        .collect();
    drop(producer);

    let mut random = 0x9E37_79B9;
    let mut polled = 0;
    loop {
        match poller.poll_take(1 + pseudo_random(&mut random) % 5) {
            Ok(mut events) => polled += (&mut events).count(),
            Err(Polling::NoEvents) => thread::yield_now(),
            Err(Polling::Shutdown) => break,
        }
        if pseudo_random(&mut random).is_multiple_of(256) {
            thread::sleep(Duration::from_millis(1)); // Let all producers fall asleep.
        }
    }
    let published: usize = threads.into_iter().map(|t| t.join().unwrap()).sum();
    assert_eq!(polled, published);
}

/// The consumer frees just enough slots and then does nothing until the producer is back.
fn producer_needs_only_its_own_slots<W: WaitStrategy>(strategy: W) {
    let (mut poller, builder) = build_single_producer(64, || (), strategy).event_poller();
    let mut producer = builder.build();
    producer.batch_publish(64, |_| {});
    let (tx, rx) = mpsc::channel();
    let batches = [1, 2, 31, 63, 64, 1];
    let publisher = thread::spawn(move || {
        for n in batches {
            producer.batch_publish(n, |_| {});
            tx.send(()).unwrap();
        }
    });
    for n in batches {
        thread::sleep(Duration::from_millis(10));
        if n > 1 {
            drop(poller.poll_take(n as u64 - 1).unwrap());
            thread::sleep(Duration::from_millis(10));
        }
        assert!(rx.try_recv().is_err(), "one slot is missing");
        drop(poller.poll_take(1).unwrap());
        rx.recv().unwrap();
    }
    publisher.join().unwrap();
}

/// The last stage waits for a gate, so only the gate can get the producer going again.
fn gate_frees_slots<W: WaitStrategy>(strategy: W) {
    let (builder, [gate]) = build_single_producer(8, || (), strategy).new_gates();
    let mut producer = builder
        .handle_events_with(|_: &(), _, _| {})
        .and_then_with_dependents(std::slice::from_ref(&gate))
        .handle_events_with(|_: &(), _, _| {})
        .build();
    let (tx, rx) = mpsc::channel();
    let publisher = thread::spawn(move || {
        for sequence in 0..40 {
            producer.publish(|_| {});
            tx.send(sequence).unwrap();
        }
    });
    for opened in [-1, 0, 5, 20, 39] {
        gate.set(opened);
        let last = (opened + 8).min(39);
        while rx.recv().unwrap() < last {}
        thread::sleep(Duration::from_millis(10));
        assert!(rx.try_recv().is_err(), "the gate is closed");
    }
    publisher.join().unwrap();
}

/// One clone is dropped while another one sleeps. The latter then shuts the disruptor down.
fn shutdown_after_clone_waited<W: WaitStrategy>(strategy: W) {
    let (mut poller, builder) = build_multi_producer(64, || (), strategy).event_poller();
    let mut producer = builder.build();
    let mut clone = producer.clone();
    producer.batch_publish(64, |_| {});
    let publisher = thread::spawn(move || clone.publish(|_| {}));
    thread::sleep(Duration::from_millis(20));
    drop(producer);
    thread::sleep(Duration::from_millis(20));
    assert!(!publisher.is_finished());
    assert_eq!(poller.poll().unwrap().len(), 64);
    publisher.join().unwrap();
    assert_eq!(poller.poll().unwrap().len(), 1);
    assert!(matches!(poller.poll(), Err(Polling::Shutdown)));
}

/// A barrier written by a user may block, panic and call the strategy.
struct Foreign<N> {
    available: AtomicI64,
    panics: AtomicBool,
    notifier: N,
}

impl<N: WakeupNotifier> Barrier for Foreign<N> {
    fn get_after(&self, _prev: Sequence) -> Sequence {
        self.notifier.wake();
        assert!(!self.panics.load(Ordering::Relaxed), "user panic");
        self.available.load(Ordering::Relaxed)
    }
}

fn foreign_barrier_may_do_anything<W: WaitStrategy>(strategy: W) {
    let barrier = Arc::new(Foreign {
        available: AtomicI64::new(-1),
        panics: AtomicBool::new(false),
        notifier: strategy.notifier(),
    });
    let spawn = |requested: Sequence| {
        let (mut waiter, barrier) = (strategy.new_waiter(), barrier.clone());
        thread::spawn(move || {
            let shutdown = crossbeam_utils::CachePadded::new(AtomicI64::new(-1));
            let wait = || waiter.wait_for(requested, &*barrier, &shutdown);
            match catch_unwind(AssertUnwindSafe(wait)) {
                Ok(WaitOutcome::Available { upper }) => Some(upper),
                Ok(_) => unreachable!("neither shutdown nor timeout"),
                Err(_) => None,
            }
        })
    };

    let waiting = [spawn(0), spawn(0)];
    thread::sleep(Duration::from_millis(20));
    barrier.available.store(0, Ordering::Relaxed);
    strategy.notifier().wake();
    for thread in waiting {
        assert_eq!(thread.join().unwrap(), Some(0));
    }

    // The panic hits the thread that owns the barrier, not the one that wakes it.
    let waiting = spawn(1);
    thread::sleep(Duration::from_millis(20));
    barrier.panics.store(true, Ordering::Relaxed);
    strategy.notifier().wake();
    assert_eq!(waiting.join().unwrap(), None);

    // The strategy still works.
    barrier.panics.store(false, Ordering::Relaxed);
    let waiting = spawn(1);
    thread::sleep(Duration::from_millis(20));
    barrier.available.store(1, Ordering::Relaxed);
    strategy.notifier().wake();
    assert_eq!(waiting.join().unwrap(), Some(1));
}
