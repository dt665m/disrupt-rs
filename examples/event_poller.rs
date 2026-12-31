use disrupt_rs::{BusySpin, Polling, Producer, build_single_producer};
use std::thread;

fn main() {
    let (mut poller, builder) = build_single_producer(16, u64::default, BusySpin).event_poller();
    let mut producer = builder.build();

    for price in 100..110 {
        producer.publish(|slot| *slot = price);
    }
    drop(producer);

    // Dropping the guard releases its entire batch, including unread events.
    loop {
        match poller.poll_take(4) {
            Ok(mut events) => {
                println!("batch of {}", events.len());
                for (sequence, price) in &mut events {
                    println!("{sequence} = {price}");
                }
            }
            Err(Polling::NoEvents) => thread::yield_now(),
            Err(Polling::Shutdown) => break,
        }
    }
}
