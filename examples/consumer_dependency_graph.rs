use disrupt_rs::{BlockingWaitStrategy, Producer, Sequence, build_single_producer};
use std::{slice, sync::mpsc, thread};

fn main() {
    let (builder, [recorded]) =
        build_single_producer(8, u64::default, BlockingWaitStrategy::default()).new_gates::<1>();
    let (send, entries) = mpsc::channel();
    let mut producer = builder
        .handle_events_with(move |value: &u64, sequence: Sequence, _| {
            send.send((sequence, *value)).unwrap();
        })
        // Apply each entry only after the journal has recorded it.
        .and_then_with_dependents(slice::from_ref(&recorded))
        .handle_events_with(|value: &u64, sequence: Sequence, _| {
            println!("applying {sequence} = {value}");
        })
        .build();

    let mut journal = Vec::new();
    thread::scope(|scope| {
        scope.spawn(move || {
            for value in 1..=10 {
                producer.publish(|slot| *slot = value);
            }
        });

        for (sequence, value) in entries {
            journal.push(value);
            recorded.set(sequence);
        }
    });
    println!("in-memory journal = {journal:?}");
}
