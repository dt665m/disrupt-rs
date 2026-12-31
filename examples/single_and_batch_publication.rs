use disrupt_rs::{BusySpin, Producer, Sequence, build_single_producer};

fn main() {
    let mut producer = build_single_producer(8, u64::default, BusySpin)
        .handle_events_with(|price: &u64, sequence: Sequence, end_of_batch: bool| {
            println!("{sequence} = {price}, end of batch = {end_of_batch}");
        })
        .build();

    producer.publish(|price| *price = 100);
    let prices = [101, 102, 103, 104, 105];
    producer.batch_publish(prices.len(), |slots| {
        for (slot, price) in slots.zip(prices) {
            *slot = price;
        }
    });
}
