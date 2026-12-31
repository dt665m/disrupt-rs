use disrupt_rs::{
    EventHandler, EventHandlerChainExt, EventHandlerWithState, Producer, Sequence,
    YieldingWaitStrategy, build_multi_producer, build_single_producer,
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
        mpsc,
    },
    thread,
};

struct Count(Arc<AtomicUsize>);

impl EventHandler<usize> for Count {
    fn on_event(&mut self, _: &usize, _: Sequence, _: bool) {
        self.0.fetch_add(1, Relaxed);
    }
}

struct Sum(Arc<AtomicUsize>);

impl EventHandlerWithState<usize, usize> for Sum {
    fn on_event(&mut self, total: &mut usize, value: &usize, _: Sequence, _: bool) {
        *total += value;
        self.0.store(*total, Relaxed);
    }
}

#[test]
fn chained_closure_observes_the_preceding_handler_on_each_event() {
    let count = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = mpsc::channel();
    let handler = Count(count.clone()).chain(move |value: &usize, seq, _| {
        tx.send((seq, *value, count.load(Relaxed))).unwrap();
    });
    let mut producer = build_single_producer(8, || 0, YieldingWaitStrategy)
        .handle_events_with(handler)
        .build();
    for value in 1..=16 {
        producer.publish(|e| *e = value * 2);
    }
    drop(producer);
    assert!(
        rx.try_iter()
            .eq((1..=16).map(|n| (n as Sequence - 1, n * 2, n)))
    );
}

#[test]
fn downstream_handler_waits_for_both_stateless_and_stateful_handlers() {
    let count = Arc::new(AtomicUsize::new(0));
    let total = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = mpsc::channel();
    let producer = build_multi_producer(64, || 0, YieldingWaitStrategy)
        .handle_events_with(Count(count.clone()))
        .handle_events_and_state_with(Sum(total.clone()), || 0)
        .and_then()
        .handle_events_with({
            let count = count.clone();
            let total = total.clone();
            move |value: &usize, seq, _| {
                tx.send((seq, *value, count.load(Relaxed), total.load(Relaxed)))
                    .unwrap()
            }
        })
        .build();
    thread::scope(|scope| {
        for (mut handle, value) in [(producer.clone(), 2), (producer, 3)] {
            scope.spawn(move || {
                for _ in 0..100 {
                    handle.publish(|e| *e = value);
                }
            });
        }
    });

    assert_eq!(count.load(Relaxed), 200);
    assert_eq!(total.load(Relaxed), 500);
    let mut expected_sum = 0;
    for n in 1..=200 {
        let (seq, value, seen, sum) = rx.try_recv().unwrap();
        expected_sum += value;
        assert_eq!(seq, n as Sequence - 1);
        assert!(seen >= n, "counter was behind at {seq}");
        assert!(sum >= expected_sum, "running total was behind at {seq}");
    }
    assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
}
