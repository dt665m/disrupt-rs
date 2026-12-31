use disrupt_rs::{
    BlockingWaitStrategy, Polling, Producer, Sequence, build_single_producer,
    wait_strategies::WaitStrategy,
};
use std::{slice, thread};

fn main() {
    let strategy = BlockingWaitStrategy::default();
    let mut waiter = strategy.new_waiter();
    let (mut poller, builder) = build_single_producer(8, u64::default, strategy).event_poller();
    let (builder, [confirmed]) = builder.new_gates::<1>();
    let mut producer = builder
        .and_then_with_dependents(slice::from_ref(&confirmed))
        .handle_events_with(|amount: &u64, sequence: Sequence, _| {
            println!("confirmed {sequence} amount {amount}");
        })
        .build();

    let mut ledger = Vec::new();
    thread::scope(|scope| {
        // The last producer joins the downstream handler, so keep polling on this thread.
        scope.spawn(move || {
            for amount in 1..=10 {
                producer.publish(|slot| *slot = amount);
            }
        });

        loop {
            let mut events = match poller.poll_wait(&mut waiter) {
                Ok(events) => events,
                Err(Polling::NoEvents) => continue,
                Err(Polling::Shutdown) => break,
            };
            for (sequence, &amount) in &mut events {
                ledger.push((sequence, amount));
            }
            drop(events);

            // The downstream handler needs both the cursor and this confirmation.
            let &(last, _) = ledger.last().unwrap();
            confirmed.set(last);
        }
    });
    println!("in-memory ledger = {ledger:?}");
}
