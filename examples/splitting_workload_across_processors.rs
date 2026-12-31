use disrupt_rs::{BusySpin, Producer, Sequence, build_single_producer};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

fn main() {
    let even = Arc::new(AtomicU64::new(0));
    let odd = Arc::new(AtomicU64::new(0));

    // Both processors see every event. The sequence assigns the work to one of them.
    let partition = |parity: Sequence, sum: Arc<AtomicU64>| {
        move |value: &u64, sequence: Sequence, _| {
            if sequence % 2 == parity {
                sum.fetch_add(*value, Ordering::Relaxed);
            }
        }
    };
    let mut producer = build_single_producer(16, u64::default, BusySpin)
        .handle_events_with(partition(0, Arc::clone(&even)))
        .handle_events_with(partition(1, Arc::clone(&odd)))
        .build();

    for value in 0..100 {
        producer.publish(|slot| *slot = value);
    }
    drop(producer);

    let even = even.load(Ordering::Relaxed);
    let odd = odd.load(Ordering::Relaxed);
    println!("even sum = {even}, odd sum = {odd}, total = {}", even + odd);
}
