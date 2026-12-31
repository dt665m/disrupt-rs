use disrupt_rs::{BusySpin, Producer, Sequence, build_multi_producer};
use std::thread;

enum Event {
    Login(u32),
    Logout(u32),
    Order {
        user_id: u32,
        price: u64,
        quantity: u64,
    },
    Heartbeat,
}

fn main() {
    let mut producer = build_multi_producer(64, || Event::Heartbeat, BusySpin)
        .handle_events_with(|event: &Event, sequence: Sequence, _| match event {
            Event::Login(id) => println!("{sequence} login {id}"),
            Event::Logout(id) => println!("{sequence} logout {id}"),
            Event::Order {
                user_id,
                price,
                quantity,
            } => {
                println!("{sequence} order {user_id} total {}", price * quantity);
            }
            Event::Heartbeat => println!("{sequence} heartbeat"),
        })
        .build();

    thread::scope(|scope| {
        for user_id in 1..=2 {
            let mut session = producer.clone();
            scope.spawn(move || {
                session.publish(|event| *event = Event::Login(user_id));
                session.publish(|event| {
                    *event = Event::Order {
                        user_id,
                        price: 100,
                        quantity: 10,
                    };
                });
                session.publish(|event| *event = Event::Logout(user_id));
            });
        }
    });
    producer.publish(|event| *event = Event::Heartbeat);
}
