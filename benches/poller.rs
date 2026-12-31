mod common;

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use disrupt_rs::{BusySpin, Polling, build_multi_producer, build_single_producer};
use std::thread;

const CAPACITY: usize = 128;

fn poller(c: &mut Criterion) {
    let mut group = c.benchmark_group("poller");
    for size in [1, 10, 100] {
        group.throughput(Throughput::Elements(size as u64));

        let (completed, mut receive) = common::receiver(size);
        let (mut poller, builder) = build_single_producer(CAPACITY, || 0, BusySpin).event_poller();
        let mut producer = builder.build();
        let consumer = thread::spawn(move || {
            loop {
                match poller.poll() {
                    Ok(mut guard) => {
                        for (_, &value) in &mut guard {
                            receive(value);
                        }
                    }
                    Err(Polling::NoEvents) => continue,
                    Err(Polling::Shutdown) => break,
                }
            }
        });
        common::round_trip(
            &mut group,
            BenchmarkId::new("poll", size),
            [&completed],
            1,
            |_| common::publish_batch(&mut producer, 0..size),
        );
        drop(producer);
        consumer.join().unwrap();

        let (completed, mut receive) = common::receiver(size);
        let mut producer = build_single_producer(CAPACITY, || 0, BusySpin)
            .handle_events_with(move |value: &usize, _, _| receive(*value))
            .build();
        common::round_trip(
            &mut group,
            BenchmarkId::new("managed", size),
            [&completed],
            1,
            |_| common::publish_batch(&mut producer, 0..size),
        );
    }
}

fn mp_backlog(c: &mut Criterion) {
    const SLOTS: usize = 1 << 16;
    let mut group = c.benchmark_group("poller/mp_refill_and_drain");
    group.throughput(Throughput::Elements(SLOTS as u64));
    // One active writer isolates the cost of resuming a partially read batch.
    for (name, limit) in [("one", 1), ("word", 64), ("all", u64::MAX)] {
        let (mut poller, builder) = build_multi_producer(SLOTS, || 0, BusySpin).event_poller();
        let mut producer = builder.build();
        group.bench_function(name, |b| {
            b.iter(|| {
                common::publish_batch(&mut producer, 0..SLOTS);
                // This benchmark fills and drains the ring on the same thread.
                std::hint::black_box(&mut poller);
                let mut read = 0;
                while read < SLOTS {
                    let mut guard = poller.poll_take(limit).unwrap();
                    assert_eq!(guard.len(), (SLOTS - read).min(limit as usize));
                    for (_, &value) in &mut guard {
                        assert_eq!(value, read);
                        read += 1;
                    }
                }
            });
        });
    }
}

criterion_group!(benches, poller, mp_backlog);
criterion_main!(benches);
