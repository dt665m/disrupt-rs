// Workload inspired by https://medium.com/@trunghuynh/rust-101-rust-crossbeam-vs-java-disruptor-a-wow-feeling-27eaffcda9cb
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use crossbeam_channel::bounded;
use disrupt_rs::{BusySpin, Producer, build_multi_producer, build_single_producer};
use std::{
    hint::black_box,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    thread,
};

const CAPACITY: usize = 32_768;
const BATCH_SIZE: usize = 2_000;
const EVENTS_PER_PRODUCER: usize = BATCH_SIZE * 128;

fn channel(producers: usize) {
    let (tx, rx) = bounded(CAPACITY);
    let total = AtomicUsize::new(0);
    thread::scope(|scope| {
        scope.spawn(|| {
            for value in rx {
                total.fetch_add(value, Relaxed);
            }
        });
        for _ in 0..producers {
            let tx = tx.clone();
            scope.spawn(move || {
                for _ in 0..EVENTS_PER_PRODUCER {
                    tx.send(black_box(1)).unwrap();
                }
            });
        }
        drop(tx);
    });
    assert_eq!(total.into_inner(), producers * EVENTS_PER_PRODUCER);
}

fn publish(mut producer: impl Producer<usize>) {
    for _ in 0..EVENTS_PER_PRODUCER / BATCH_SIZE {
        producer.batch_publish(BATCH_SIZE, |slots| {
            for value in slots {
                *value = black_box(1);
            }
        });
    }
}

fn disruptor(producers: usize) {
    let total = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&total);
    let receive = move |value: &usize, _, _| {
        counter.fetch_add(*value, Relaxed);
    };
    thread::scope(|scope| {
        if producers == 1 {
            let producer = build_single_producer(CAPACITY, || 0, BusySpin)
                .handle_events_with(receive)
                .build();
            scope.spawn(move || publish(producer));
        } else {
            let producer = build_multi_producer(CAPACITY, || 0, BusySpin)
                .handle_events_with(receive)
                .build();
            for _ in 0..producers {
                let producer = producer.clone();
                scope.spawn(move || publish(producer));
            }
        }
    });
    assert_eq!(total.load(Relaxed), producers * EVENTS_PER_PRODUCER);
}

fn counters(c: &mut Criterion) {
    // Include initialization, publishing, draining and joining for both transports.
    let mut group = c.benchmark_group("atomic_counters_end_to_end");
    for (mode, producers) in [("spsc", 1), ("mpsc", 2)] {
        group.throughput(Throughput::Elements(
            (producers * EVENTS_PER_PRODUCER) as u64,
        ));
        group.bench_function(BenchmarkId::new("crossbeam_send", mode), |b| {
            b.iter(|| channel(producers))
        });
        group.bench_function(
            BenchmarkId::new(format!("disruptor_batch_{BATCH_SIZE}"), mode),
            |b| b.iter(|| disruptor(producers)),
        );
    }
}

criterion_group!(benches, counters);
criterion_main!(benches);
