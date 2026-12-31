use disrupt_rs::{BusySpin, Producer, Sequence, build_single_producer};
use std::{cell::Cell, rc::Rc};

fn main() {
    let mut producer = build_single_producer(8, u64::default, BusySpin)
        .handle_events_and_state_with(
            |total: &mut Rc<Cell<u64>>, amount: &u64, sequence: Sequence, _| {
                total.set(total.get() + amount);
                println!("balance after {sequence} = {}", total.get());
            },
            // Rc stays on the consumer thread that creates it.
            Rc::default,
        )
        .build();

    for amount in 1..=10 {
        producer.publish(|slot| *slot = amount);
    }
}
