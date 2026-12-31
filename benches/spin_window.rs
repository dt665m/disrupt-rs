mod common;

use criterion::{
    BenchmarkGroup, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main,
    measurement::WallTime,
};
use disrupt_rs::{
    BusySpin, LiteBlockingWaitStrategy, build_single_producer, wait_strategies::WaitStrategy,
};
use std::hint::spin_loop;

const RING_SIZE: usize = 1024;
const EVENTS_PER_ITER: usize = 16_384;
const BATCH_SIZE: usize = 64;

fn run(
    group: &mut BenchmarkGroup<WallTime>,
    id: BenchmarkId,
    gap_spins: u32,
    strategy: impl WaitStrategy,
) {
    let (completed, mut receive) = common::receiver(EVENTS_PER_ITER);
    let mut producer = build_single_producer(RING_SIZE, || 0, strategy)
        .handle_events_with(move |value: &usize, _, _| receive(*value))
        .build();

    common::round_trip(group, id, [&completed], 1, |_| {
        common::publish_batch(&mut producer, 0..BATCH_SIZE);
        for start in (BATCH_SIZE..EVENTS_PER_ITER).step_by(BATCH_SIZE) {
            for _ in 0..gap_spins {
                spin_loop();
            }
            common::publish_batch(&mut producer, start..start + BATCH_SIZE);
        }
    });
}

fn spin_window(c: &mut Criterion) {
    let mut group = c.benchmark_group("spin_window_spsc");
    group.throughput(Throughput::Elements(EVENTS_PER_ITER as u64));
    for gap in [0, 50, 200, 1_000] {
        let id = BenchmarkId::new("busyspin", format!("gap_spins={gap}"));
        run(&mut group, id, gap, BusySpin);
        for tries in [0, 1_000, 10_000] {
            let id = BenchmarkId::new(
                "liteblocking_spin",
                format!("gap_spins={gap}, spin_tries={tries}"),
            );
            run(
                &mut group,
                id,
                gap,
                LiteBlockingWaitStrategy::default().with_spin_tries(tries),
            );
        }
    }
}

criterion_group!(benches, spin_window);
criterion_main!(benches);
