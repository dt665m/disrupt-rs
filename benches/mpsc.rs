mod burst;
mod common;

use burst::Publication;
use criterion::{
    BenchmarkGroup, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main,
    measurement::WallTime,
};
use crossbeam_utils::CachePadded;
use disrupt_rs::{BusySpin, EventHandler, Producer, Sequence, build_multi_producer};
use std::{
    hint::spin_loop,
    sync::{
        Arc,
        atomic::{
            AtomicU64,
            Ordering::{Acquire, Relaxed, Release},
        },
    },
    thread,
};

const CAPACITY: usize = 256;
const PRODUCERS: usize = 2;

fn run<const WRITERS: usize, const READERS: usize>(
    group: &mut BenchmarkGroup<WallTime>,
    id: BenchmarkId,
    completed: [&AtomicU64; READERS],
    workers: [impl FnMut() + Send + 'static; WRITERS],
) {
    // All writers start together. No one starts the next round until every reader catches up.
    let start = Arc::new(CachePadded::new(AtomicU64::new(0)));
    let handles = workers.map(|mut publish| {
        let start = Arc::clone(&start);
        thread::spawn(move || {
            let mut last = 0;
            loop {
                let generation = start.load(Acquire);
                if generation == last {
                    spin_loop();
                } else if generation == u64::MAX {
                    return;
                } else {
                    last = generation;
                    publish();
                }
            }
        })
    });

    common::round_trip(group, id, completed, WRITERS as u64, |generation| {
        start.store(generation, Release)
    });
    start.store(u64::MAX, Release);
    for handle in handles {
        handle.join().unwrap();
    }
}

fn mpsc(c: &mut Criterion) {
    let mut group = c.benchmark_group("mpsc");

    let handoffs = Arc::new(AtomicU64::new(0));
    let workers = std::array::from_fn::<_, PRODUCERS, _>(|_| {
        let handoffs = Arc::clone(&handoffs);
        move || {
            handoffs.fetch_add(1, Relaxed);
        }
    });
    run(
        &mut group,
        BenchmarkId::from_parameter("worker_handoff"),
        [&handoffs],
        workers,
    );

    let bursts = [1, 10, 100];
    for size in bursts {
        group.throughput(Throughput::Elements((size * PRODUCERS) as u64));

        let (completed, receive) = common::receiver(size);
        let (send, consumer) = burst::channel(CAPACITY, size, receive);
        run(
            &mut group,
            BenchmarkId::new("crossbeam_send", size),
            [&completed],
            [send.clone(), send],
        );
        consumer.join().unwrap();
    }

    for (name, publication) in [
        ("disruptor_publish", Publication::Individual),
        ("disruptor_batch", Publication::Batch),
    ] {
        for size in bursts {
            group.throughput(Throughput::Elements((size * PRODUCERS) as u64));
            let (completed, mut receive) = common::receiver(size);
            let producer = build_multi_producer(CAPACITY, || 0, BusySpin)
                .handle_events_with(move |value: &usize, _, _| receive(*value))
                .build();
            let workers = [producer.clone(), producer]
                .map(|mut producer| move || publication.send(&mut producer, size));
            run(
                &mut group,
                BenchmarkId::new(name, size),
                [&completed],
                workers,
            );
        }
    }

    stream::<2>(&mut group);
    stream::<4>(&mut group);
}

fn stream<const WRITERS: usize>(group: &mut BenchmarkGroup<WallTime>) {
    const PER_WRITER: usize = 65_536;
    group.throughput(Throughput::Elements((WRITERS * PER_WRITER) as u64));
    let (ack, receive) = ordered_reader::<WRITERS>(PER_WRITER);
    let producer = build_multi_producer(4096, Default::default, BusySpin)
        .handle_events_with(receive)
        .build();
    run(
        group,
        BenchmarkId::new("stream_writers", WRITERS),
        [&ack],
        ordered_workers::<WRITERS>(producer, PER_WRITER, Publication::Individual),
    );
}

fn ordered_workers<const WRITERS: usize>(
    producer: impl Producer<(u64, u64)> + Clone,
    size: usize,
    publication: Publication,
) -> [impl FnMut(); WRITERS] {
    std::array::from_fn(|writer| {
        let mut producer = producer.clone();
        let mut next = 1;
        move || {
            let mut write = |slot: &mut (u64, u64)| {
                *slot = (writer as u64, next);
                next += 1;
            };
            match publication {
                Publication::Batch => producer.batch_publish(size, |slots| slots.for_each(write)),
                Publication::Individual => {
                    for _ in 0..size {
                        producer.publish(&mut write);
                    }
                }
            }
        }
    })
}

fn ordered_reader<const WRITERS: usize>(
    size: usize,
) -> (Arc<CachePadded<AtomicU64>>, impl EventHandler<(u64, u64)>) {
    let completed = Arc::new(CachePadded::new(AtomicU64::new(0)));
    let progress = Arc::clone(&completed);
    let mut next = [1; WRITERS];
    let mut sequence = 0;
    let mut bursts = 0;
    let mut remaining = size * WRITERS;
    let receive = move |&(writer, value): &(u64, u64), seq: Sequence, _| {
        let expected = &mut next[writer as usize];
        assert_eq!((seq, value), (sequence, *expected));
        *expected += 1;
        sequence += 1;
        remaining -= 1;
        if remaining == 0 {
            assert_eq!(next, [sequence as u64 / WRITERS as u64 + 1; WRITERS]);
            bursts += WRITERS as u64;
            progress.store(bursts, Relaxed);
            remaining = size * WRITERS;
        }
    };
    (completed, receive)
}

fn multicast(c: &mut Criterion) {
    let mut group = c.benchmark_group("multicast");
    // Count each published event once, regardless of how many readers see it.
    for size in [63, 64, 65] {
        group.throughput(Throughput::Elements((size * PRODUCERS) as u64));
        let reader = || ordered_reader::<PRODUCERS>(size);
        let (ack, only) = reader();
        let producer = build_multi_producer(CAPACITY, Default::default, BusySpin)
            .handle_events_with(only)
            .build();
        run(
            &mut group,
            BenchmarkId::new("one_reader", size),
            [&ack],
            ordered_workers::<PRODUCERS>(producer, size, Publication::Batch),
        );

        let [(ack1, first), (ack2, second), (ack3, third), (ack4, fourth)] =
            std::array::from_fn(|_| reader());
        let producer = build_multi_producer(CAPACITY, Default::default, BusySpin)
            .handle_events_with(first)
            .handle_events_with(second)
            .handle_events_with(third)
            .handle_events_with(fourth)
            .build();
        run(
            &mut group,
            BenchmarkId::new("four_readers", size),
            [&ack1, &ack2, &ack3, &ack4],
            ordered_workers::<PRODUCERS>(producer, size, Publication::Batch),
        );
    }
}

criterion_group!(benches, mpsc, multicast);
criterion_main!(benches);
