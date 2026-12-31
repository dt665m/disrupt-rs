use criterion::{BenchmarkGroup, BenchmarkId, measurement::WallTime};
use disrupt_rs::Producer;
use std::{
    hint::spin_loop,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

// Each producer sends 0..size in order. Only the last value acknowledges a burst.
pub fn receiver(size: usize) -> (Arc<AtomicU64>, impl FnMut(usize)) {
    let completed = Arc::new(AtomicU64::new(0));
    let count = Arc::clone(&completed);
    let last = size - 1;
    let mut bursts = 0;
    (completed, move |value| {
        if value == last {
            bursts += 1;
            count.store(bursts, Relaxed);
        }
    })
}

pub fn publish_batch(producer: &mut impl Producer<usize>, values: Range<usize>) {
    producer.batch_publish(values.len(), |slots| {
        for (slot, value) in slots.zip(values) {
            *slot = value;
        }
    });
}

pub fn round_trip<const READERS: usize>(
    group: &mut BenchmarkGroup<WallTime>,
    id: BenchmarkId,
    completed: [&AtomicU64; READERS],
    bursts_per_round: u64,
    mut start: impl FnMut(u64),
) {
    let mut expected = 0;
    group.bench_function(id, |b| {
        b.iter(|| {
            expected += bursts_per_round;
            start(expected);
            let done = || completed.iter().all(|ack| ack.load(Relaxed) == expected);
            // Keep clock reads out of short handoffs and amortize them on long rounds.
            let mut waiting_since = None;
            loop {
                for _ in 0..16_384 {
                    if done() {
                        return;
                    }
                    spin_loop();
                }
                let now = Instant::now();
                assert!(
                    now.duration_since(*waiting_since.get_or_insert(now)) < Duration::from_secs(5),
                    "no acknowledgement for burst {expected}"
                );
            }
        });
    });
}
