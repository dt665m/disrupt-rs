mod burst;
mod common;

use burst::Publication;
use criterion::{
    BenchmarkGroup, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main,
    measurement::WallTime,
};
use disrupt_rs::{
    BusySpin, LiteBlockingWaitStrategy, Sequence, build_single_producer,
    wait_strategies::WaitStrategy,
};

const CAPACITY: usize = 128;

fn managed(
    group: &mut BenchmarkGroup<WallTime>,
    size: usize,
    name: &str,
    strategy: impl WaitStrategy,
    publication: Publication,
) {
    let (completed, mut receive) = common::receiver(size);
    let mut producer = build_single_producer(CAPACITY, || 0, strategy)
        .handle_events_with(move |value: &usize, _, _| receive(*value))
        .build();

    common::round_trip(group, BenchmarkId::new(name, size), [&completed], 1, |_| {
        publication.send(&mut producer, size)
    });
}

fn spsc(c: &mut Criterion) {
    let mut group = c.benchmark_group("spsc");
    for size in [1, 10, 100] {
        group.throughput(Throughput::Elements(size as u64));
        let (completed, receive) = common::receiver(size);
        let (send, consumer) = burst::channel(CAPACITY, size, receive);
        common::round_trip(
            &mut group,
            BenchmarkId::new("crossbeam_send", size),
            [&completed],
            1,
            move |_| send(),
        );
        consumer.join().unwrap();

        managed(
            &mut group,
            size,
            "publish_busy_spin",
            BusySpin,
            Publication::Individual,
        );
        managed(
            &mut group,
            size,
            "batch_busy_spin",
            BusySpin,
            Publication::Batch,
        );
        managed(
            &mut group,
            size,
            "batch_lite_blocking",
            LiteBlockingWaitStrategy::default(),
            Publication::Batch,
        );
    }
}

fn refill(c: &mut Criterion) {
    const SLOTS: usize = 4096;
    let mut group = c.benchmark_group("spsc/refill");
    // Release each refill on the same thread so handoff latency doesn't
    // dominate the cost of publishing and refreshing the reuse limit.
    for (name, size, publication) in [
        ("publish", SLOTS, Publication::Individual),
        ("batch_8", 8, Publication::Batch),
        ("batch_63", 63, Publication::Batch),
        ("batch_64", 64, Publication::Batch),
    ] {
        // Width 63 leaves one slot unused, rotating the start on each pass.
        let events = SLOTS / size * size;
        group.throughput(Throughput::Elements(events as u64));
        let (mut poller, builder) = build_single_producer(SLOTS, || 0, BusySpin).event_poller();
        let mut producer = builder.build();
        group.bench_function(name, |b| {
            b.iter(|| {
                for _ in 0..SLOTS / size {
                    publication.send(&mut producer, size);
                }
                std::hint::black_box(&mut poller);
                assert_eq!(poller.poll().unwrap().len(), events);
            });
        });
    }
}

fn stream(c: &mut Criterion) {
    const EVENTS: usize = 65_536;
    let mut group = c.benchmark_group("spsc/stream");
    group.throughput(Throughput::Elements(EVENTS as u64));

    // Acknowledge only after many laps. The small rings force the producer
    // to wait for reuse even with a fast reader.
    for (name, width, capacity) in [
        ("publish", 1, 4096),
        ("batch_8", 8, 4096),
        ("batch_64", 64, 4096),
        ("publish", 1, 1),
        ("publish", 1, 8),
        ("batch_64", 64, CAPACITY),
        ("batch_128", 128, CAPACITY),
    ] {
        let (completed, mut receive) = common::receiver(EVENTS);
        let mut next = 0;
        let mut producer = build_single_producer(capacity, || usize::MAX, BusySpin)
            .handle_events_with(move |value: &usize, sequence: Sequence, _| {
                assert_eq!(sequence, next);
                assert_eq!(*value, next as usize % EVENTS);
                next += 1;
                receive(*value);
            })
            .build();

        common::round_trip(
            &mut group,
            BenchmarkId::new(name, capacity),
            [&completed],
            1,
            |_| {
                if width == 1 {
                    Publication::Individual.send(&mut producer, EVENTS);
                } else {
                    for start in (0..EVENTS).step_by(width) {
                        common::publish_batch(&mut producer, start..start + width);
                    }
                }
            },
        );
    }
}

criterion_group!(benches, spsc, refill, stream);
criterion_main!(benches);
